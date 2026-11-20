//! Markdown pagination and shaping.
//!
//! A port of the WPF viewer's rich rendering path (`BuildFlowDocument` plus
//! the `Build*` converters) onto the reader's page model. Blocks become laid
//! lines with style spans; lines flow into Letter pages; headings feed the
//! outline and `#anchor` links resolve against heading slugs.
//!
//! Layout runs in y-down coordinates with cosmic-text and flips to the
//! reader's y-up page space on output, so the rest of the viewer (tiling,
//! selection, search) sees Markdown pages exactly like PDF pages.
//!
//! [`MdFlow`] picks Letter pages or a reflowed column cut into seamless
//! strips. Local images that decoded are set on lines of their own; any
//! other image keeps the WPF fallback of its alt text.
//!
//! Deliberate limits, noted where they bite: code has no syntax
//! highlighting, link URLs are not validated here (the viewer allows only
//! safe schemes at click time), and an image inside running text is set on
//! its own line rather than inline.

use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, Weight};

use crate::geometry::RectF;

use super::model::{Block, Inline, TableAlign, plain_text, slug};
use super::theme::{
    BODY_SIZE, CELL_PAD_X, CELL_PAD_Y, CODE_BOTTOM, CODE_PAD_X, CODE_PAD_Y, CODE_SIZE, CODE_TOP,
    H1_TOP, HEADING_BOTTOM, HEADING_RULE_PADDING, HTML_SIZE, LIST_GAP, LIST_INDENT, MARGIN_X,
    MARGIN_Y, OTHER_HEADING_TOP, PAGE_HEIGHT, PAGE_WIDTH, PARAGRAPH_GAP, QUOTE_BAR, QUOTE_GAP,
    QUOTE_PAD_Y, QUOTE_PADDING, RULE_BOTTOM, RULE_TOP, TABLE_GAP, TABLE_SIZE, TIGHT_PARAGRAPH_GAP,
    heading_size,
};

/// Content width between the page margins.
pub const CONTENT_WIDTH: f64 = PAGE_WIDTH - MARGIN_X * 2.0;
/// Content height between the page margins.
pub const CONTENT_HEIGHT: f64 = PAGE_HEIGHT - MARGIN_Y * 2.0;

/// Side padding of reflowed text: the WPF viewer's `FlowDocument.PagePadding`.
pub const REFLOW_MARGIN_X: f64 = 28.0;
/// Space above the first and below the last reflowed line.
pub const REFLOW_MARGIN_Y: f64 = 18.0;
/// The narrowest measure reflow lays out at. A narrower window scrolls
/// sideways rather than wrapping every word onto its own line.
pub const REFLOW_MIN_WIDTH: f64 = 320.0;
/// Reflowed text is one continuous column, cut into strips of about this
/// height only because the viewer compiles, searches and caches per page.
/// The strips sit edge to edge, so the cuts never show.
pub const REFLOW_STRIP_HEIGHT: f64 = 1200.0;

/// How a Markdown document is laid out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MdFlow {
    /// Letter pages with margins, like a printed document.
    Pages,
    /// One column as wide as `width`, cut into seamless strips: the text
    /// follows the window the way the WPF viewer's `FlowDocument` did.
    Reflow { width: f64 },
}

impl MdFlow {
    /// The page width this flow lays out at.
    pub fn page_width(self) -> f64 {
        match self {
            Self::Pages => PAGE_WIDTH,
            Self::Reflow { width } => width.max(REFLOW_MIN_WIDTH),
        }
    }

    fn margin_x(self) -> f64 {
        match self {
            Self::Pages => MARGIN_X,
            Self::Reflow { .. } => REFLOW_MARGIN_X,
        }
    }

    /// The tallest an image may be drawn: a page's content in page mode,
    /// where an image is never split, and a generous screenful in reflow.
    fn max_image_height(self) -> f64 {
        match self {
            Self::Pages => CONTENT_HEIGHT,
            Self::Reflow { .. } => REFLOW_STRIP_HEIGHT * 2.0,
        }
    }
}

/// A decoded image, ready to draw: premultiplied-free ARGB, one `u32` a
/// pixel, row-major.
#[derive(Clone, PartialEq, Eq)]
pub struct MdImage {
    pub width: u32,
    pub height: u32,
    pub pixels: std::sync::Arc<[u32]>,
}

impl std::fmt::Debug for MdImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Pixels are not worth printing, and layout tests compare debug
        // output: size alone identifies the image well enough.
        formatter
            .debug_struct("MdImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// The document's images, decoded once at open and shared by every relayout,
/// keyed by the URL exactly as the Markdown wrote it.
pub type MdImages = std::collections::HashMap<String, std::sync::Arc<MdImage>>;

/// A semantic ink, resolved against the tile's palette at raster time so a
/// palette change never requires relayout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdInk {
    Paper,
    Ink,
    Muted,
    Link,
    CodeBg,
    InlineCodeBg,
    Rule,
    TableHeaderBg,
}

impl MdInk {
    /// Resolve to an XRGB pixel for `palette`.
    pub fn resolve(self, palette: &super::theme::MdPalette) -> u32 {
        match self {
            Self::Paper => palette.paper,
            Self::Ink => palette.ink,
            Self::Muted => palette.muted,
            Self::Link => palette.link,
            Self::CodeBg => palette.code_bg,
            Self::InlineCodeBg => palette.inline_code_bg,
            Self::Rule => palette.rule,
            Self::TableHeaderBg => palette.table_header_bg,
        }
    }
}

/// A link target: an external URL or a same-document `#anchor` slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdLink {
    External(String),
    Anchor(String),
}

impl MdLink {
    fn from_url(url: &str) -> Self {
        url.strip_prefix('#')
            .filter(|anchor| !anchor.is_empty())
            .map_or_else(
                || Self::External(url.to_owned()),
                |anchor| Self::Anchor(anchor.to_owned()),
            )
    }
}

/// One styled span of a laid line, as byte offsets into the line text.
#[derive(Debug, Clone)]
pub struct MdSpan {
    pub start: usize,
    pub end: usize,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: bool,
    pub color: MdInk,
    pub bg: Option<MdInk>,
    pub mono: bool,
    pub link: Option<MdLink>,
}

/// One shaped glyph's horizontal extent, as byte offsets into the line text.
#[derive(Debug, Clone)]
pub struct MdGlyph {
    pub start: usize,
    pub end: usize,
    pub x: f32,
    pub w: f32,
}

/// One laid line in page space (y-up).
#[derive(Debug, Clone)]
pub struct MdLine {
    /// Page-space origin (left edge, y-up).
    pub x: f64,
    /// Page-space baseline (y-up).
    pub baseline: f64,
    /// Page-space top edge (y-up); the line spans `top - height..top`.
    pub top: f64,
    pub height: f64,
    pub width: f64,
    pub size: f32,
    pub text: String,
    pub spans: Vec<MdSpan>,
    pub glyphs: Vec<MdGlyph>,
    /// An image line: no text, and the image fills `x, top, width, height`.
    pub image: Option<std::sync::Arc<MdImage>>,
}

/// A heading for the outline, in page space.
#[derive(Debug, Clone)]
pub struct MdHeading {
    pub title: String,
    pub level: u8,
    pub slug: String,
    pub rect: RectF,
}

/// One laid page in page space (y-up).
#[derive(Debug, Clone, Default)]
pub struct MdPage {
    /// Page size. Letter in page mode; in reflow the flow's width and the
    /// strip's own height.
    pub width: f64,
    pub height: f64,
    /// Where the page starts and ends in the document, as a top-level block
    /// index plus the fraction of that block above the edge. Independent of
    /// the flow, so a reading position survives a relayout.
    pub start_position: f64,
    pub end_position: f64,
    pub lines: Vec<MdLine>,
    /// Background fills: code blocks, table headers, rules, quote bars, grid.
    pub fills: Vec<(RectF, MdInk)>,
    /// Clickable link regions in page space.
    pub links: Vec<(RectF, MdLink)>,
    pub headings: Vec<MdHeading>,
}

/// Shaping context: the font database plus the embedded families.
pub struct MdFonts {
    font_system: FontSystem,
    families: crate::text::fonts::EmbeddedFamilies,
}

impl std::fmt::Debug for MdFonts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MdFonts")
            .field("families", &self.families)
            .finish_non_exhaustive()
    }
}

impl MdFonts {
    /// Build a shaping context over the process-wide font database (see
    /// `text::fonts`): the embedded base-14 programs are the primary faces,
    /// mirroring the chrome text renderer, and system fonts supply every
    /// script they cannot cover. The system scan happens once per process;
    /// this is a clone of its face table and costs microseconds.
    pub fn new() -> Self {
        let (font_system, families) = crate::text::fonts::font_system();
        Self {
            font_system,
            families,
        }
    }
}

impl Default for MdFonts {
    fn default() -> Self {
        Self::new()
    }
}

/// Lay out a whole document into Letter pages, without images.
pub fn layout_document(fonts: &mut MdFonts, blocks: &[Block]) -> Vec<MdPage> {
    layout_document_flow(fonts, blocks, MdFlow::Pages, &MdImages::new())
}

/// Lay out a whole document in `flow`, drawing the images in `images`.
pub fn layout_document_flow(
    fonts: &mut MdFonts,
    blocks: &[Block],
    flow: MdFlow,
    images: &MdImages,
) -> Vec<MdPage> {
    let frame = Frame::new(flow, images);
    let frags = layout_blocks(fonts, blocks, &frame);
    match flow {
        MdFlow::Pages => paginate(frags),
        MdFlow::Reflow { .. } => paginate_continuous(&frags, flow.page_width()),
    }
}

/// What every block of one layout shares: where the measure sits, how tall
/// an image may be, and the decoded images.
#[derive(Clone, Copy)]
struct Frame<'i> {
    indent: f64,
    width: f64,
    max_image_height: f64,
    images: &'i MdImages,
}

impl<'i> Frame<'i> {
    fn new(flow: MdFlow, images: &'i MdImages) -> Self {
        let margin = flow.margin_x();
        Self {
            indent: margin,
            width: (flow.page_width() - margin * 2.0).max(1.0),
            max_image_height: flow.max_image_height(),
            images,
        }
    }
}

/// Documents with fewer top-level blocks than this are laid out on the
/// calling thread: spawning costs more than it saves on a page of notes.
const PARALLEL_MIN_BLOCKS: usize = 48;

/// Lay out one top-level block into its own fragment.
fn layout_block_frag(fonts: &mut MdFonts, block: &Block, frame: &Frame<'_>) -> Frag {
    let mut frag = Frag::default();
    Layer {
        fonts,
        frag: &mut frag,
        indent: frame.indent,
        width: frame.width,
        muted: false,
        gap: PARAGRAPH_GAP,
        max_image_height: frame.max_image_height,
        images: frame.images,
    }
    .layout_block(block, true);
    frag
}

/// Lay out every top-level block, in document order.
///
/// Blocks are independent — a fragment is a pure function of its block and
/// the fonts — so a long document is shaped on every core and only the
/// pagination that follows is sequential. Shaping is 90% of opening a
/// Markdown file, and it happened on the UI thread before the window could
/// show anything, so this is what decides the time to the first readable
/// page of a book-length file. The result is byte-identical to the
/// sequential layout: each thread shapes against a clone of the same font
/// database, and fragments are placed by block index rather than by the
/// order in which they finished.
fn layout_blocks(fonts: &mut MdFonts, blocks: &[Block], frame: &Frame<'_>) -> Vec<Frag> {
    // `LIMINALDOC_MD_LAYOUT_THREADS` pins the worker count for benchmarks
    // and scaling experiments; it never changes the output.
    let workers = std::env::var("LIMINALDOC_MD_LAYOUT_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| *count >= 1)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get)
                .min(8)
        });
    layout_blocks_with(fonts, blocks, workers, frame)
}

fn layout_blocks_with(
    fonts: &mut MdFonts,
    blocks: &[Block],
    workers: usize,
    frame: &Frame<'_>,
) -> Vec<Frag> {
    if workers <= 1 || blocks.len() < PARALLEL_MIN_BLOCKS {
        return blocks
            .iter()
            .map(|block| layout_block_frag(fonts, block, frame))
            .collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let claim = || {
        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (index < blocks.len()).then_some(index)
    };
    let mut slots: Vec<Option<Frag>> = (0..blocks.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut fonts = MdFonts::new();
                    let mut done = Vec::new();
                    while let Some(index) = claim() {
                        done.push((index, layout_block_frag(&mut fonts, &blocks[index], frame)));
                    }
                    done
                })
            })
            .collect();
        while let Some(index) = claim() {
            slots[index] = Some(layout_block_frag(fonts, &blocks[index], frame));
        }
        for helper in helpers {
            // A helper that panicked loses only its own fragments, which are
            // laid out again below rather than silently dropped.
            if let Ok(done) = helper.join() {
                for (index, frag) in done {
                    slots[index] = Some(frag);
                }
            }
        }
    });
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| layout_block_frag(fonts, &blocks[index], frame))
        })
        .collect()
}

/// One flattened style run: text plus its full style.
#[derive(Debug, Clone)]
struct StyledRun {
    text: String,
    bold: bool,
    italic: bool,
    strike: bool,
    underline: bool,
    color: MdInk,
    bg: Option<MdInk>,
    mono: bool,
    link: Option<MdLink>,
}

/// Base style inherited from the enclosing block.
#[derive(Debug, Clone, Copy)]
struct StyleBase {
    bold: bool,
    color: MdInk,
    mono: bool,
}

/// The inherited style while flattening nested inlines.
#[derive(Debug, Clone)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    underline: bool,
    color: MdInk,
    bg: Option<MdInk>,
    mono: bool,
    link: Option<MdLink>,
}

impl InlineStyle {
    fn run(&self, text: String) -> StyledRun {
        StyledRun {
            text,
            bold: self.bold,
            italic: self.italic,
            strike: self.strike,
            underline: self.underline,
            color: self.color,
            bg: self.bg,
            mono: self.mono,
            link: self.link.clone(),
        }
    }
}

/// Flatten nested inlines into style runs, merging adjacent runs that share a
/// style so shaping sees clean span boundaries.
fn flatten_inlines(inlines: &[Inline], base: StyleBase) -> Vec<StyledRun> {
    fn walk(inlines: &[Inline], style: &InlineStyle, runs: &mut Vec<StyledRun>) {
        for inline in inlines {
            match inline {
                Inline::Text(text) => push_run(runs, style.run(text.clone())),
                Inline::Break => {
                    let mut broken = style.clone();
                    broken.link = None;
                    push_run(runs, broken.run("\n".to_owned()));
                }
                Inline::Code(text) => {
                    let mut coded = style.clone();
                    coded.underline = false;
                    coded.bg = Some(MdInk::InlineCodeBg);
                    coded.mono = true;
                    coded.link = None;
                    push_run(runs, coded.run(text.clone()));
                }
                Inline::Emphasis(children) => {
                    let mut emphasized = style.clone();
                    emphasized.italic = true;
                    walk(children, &emphasized, runs);
                }
                Inline::Strong(children) => {
                    let mut strong = style.clone();
                    strong.bold = true;
                    walk(children, &strong, runs);
                }
                Inline::Strike(children) => {
                    let mut struck = style.clone();
                    struck.strike = true;
                    walk(children, &struck, runs);
                }
                Inline::Link { url, children, .. } => {
                    let mut linked = style.clone();
                    linked.underline = true;
                    linked.color = MdInk::Link;
                    linked.link = Some(MdLink::from_url(url));
                    walk(children, &linked, runs);
                }
                Inline::Image { alt, .. } => {
                    let captioned = InlineStyle {
                        bold: false,
                        italic: true,
                        strike: false,
                        underline: false,
                        color: MdInk::Muted,
                        bg: None,
                        mono: false,
                        link: None,
                    };
                    push_run(
                        runs,
                        captioned.run(if alt.is_empty() {
                            "[image]".to_owned()
                        } else {
                            alt.clone()
                        }),
                    );
                }
                Inline::Task(checked) => {
                    let mut tasked = style.clone();
                    tasked.mono = true;
                    tasked.link = None;
                    push_run(
                        runs,
                        tasked.run(if *checked { "\u{2611} " } else { "\u{2610} " }.to_owned()),
                    );
                }
                Inline::Html(tag) => {
                    let mut html = style.clone();
                    html.color = MdInk::Muted;
                    html.link = None;
                    push_run(runs, html.run(tag.clone()));
                }
            }
        }
    }

    let mut runs = Vec::new();
    walk(
        inlines,
        &InlineStyle {
            bold: base.bold,
            italic: false,
            strike: false,
            underline: false,
            color: base.color,
            bg: None,
            mono: base.mono,
            link: None,
        },
        &mut runs,
    );
    runs
}

fn runs_equal(left: &StyledRun, right: &StyledRun) -> bool {
    left.bold == right.bold
        && left.italic == right.italic
        && left.strike == right.strike
        && left.underline == right.underline
        && left.color == right.color
        && left.bg == right.bg
        && left.mono == right.mono
        && left.link == right.link
}

fn push_run(runs: &mut Vec<StyledRun>, run: StyledRun) {
    if run.text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut()
        && runs_equal(last, &run)
    {
        last.text.push_str(&run.text);
    } else {
        runs.push(run);
    }
}

/// An indivisible vertical band of lines (such as a table row), including its
/// full y-down vertical extent `[top, bottom)`.
#[derive(Debug, Clone, Copy)]
struct AtomicRow {
    start_line: usize,
    end_line: usize,
    top: f64,
    bottom: f64,
}

/// A laid fragment: one top-level block before pagination, in y-down
/// coordinates relative to the fragment top.
#[derive(Debug, Default)]
struct Frag {
    lines: Vec<LaidLine>,
    fills: Vec<(RectF, MdInk)>,
    links: Vec<(RectF, MdLink)>,
    headings: Vec<MdHeadingDown>,
    height: f64,
    /// Headings and section rules keep following content on the same page.
    keep_with_next: bool,
    /// Indivisible line ranges (table rows) with their full row bounds.
    atomic: Vec<AtomicRow>,
    /// Table horizontal span `(x, width)` so split tables close their top border.
    table_box: Option<(f64, f64)>,
    /// Code block vertical padding when split across pages.
    has_code_box: bool,
    /// Quote block vertical padding when split across pages.
    has_quote_box: bool,
}

impl Frag {
    /// Leading empty margin above the first visible line or decoration.
    /// Collapsed when a fragment is placed at the top of a fresh page.
    fn leading_offset(&self) -> f64 {
        let min_line = self
            .lines
            .iter()
            .map(|line| line.top)
            .fold(f64::INFINITY, f64::min);
        let min_fill = self
            .fills
            .iter()
            .map(|(rect, _)| rect.y)
            .fold(f64::INFINITY, f64::min);
        let lead = min_line.min(min_fill);
        if lead.is_finite() && lead > 0.0 {
            lead
        } else {
            0.0
        }
    }

    /// Top y-down coordinate of a split slice starting at `start`.
    fn slice_top(&self, start: usize, page_is_empty: bool) -> f64 {
        if start == 0 {
            return if page_is_empty {
                self.leading_offset()
            } else {
                0.0
            };
        }
        if let Some(row) = self.atomic.iter().find(|row| row.start_line == start) {
            return row.top;
        }
        let min_top = self.lines[start..]
            .iter()
            .map(|line| line.top)
            .fold(f64::INFINITY, f64::min);
        if !min_top.is_finite() {
            return 0.0;
        }
        let pad = if self.has_code_box {
            CODE_PAD_Y
        } else if self.has_quote_box {
            QUOTE_PAD_Y
        } else {
            0.0
        };
        (min_top - pad).max(0.0)
    }

    /// Bottom y-down coordinate of a split slice `[start, end)`.
    fn slice_bottom(&self, start: usize, end: usize) -> f64 {
        if end >= self.lines.len() {
            return self.height;
        }
        if let Some(row) = self.atomic.iter().rfind(|row| row.end_line == end) {
            return row.bottom;
        }
        let max_bottom = self.lines[start..end]
            .iter()
            .map(|line| line.top + line.height)
            .fold(0.0_f64, f64::max);
        let pad = if self.has_code_box {
            CODE_PAD_Y
        } else if self.has_quote_box {
            QUOTE_PAD_Y
        } else {
            0.0
        };
        (max_bottom + pad).min(self.height)
    }

    /// Minimum height required on a non-empty page to start this fragment
    /// without leaving a 1-line orphan or an isolated table header row.
    fn min_initial_height(&self) -> f64 {
        if self.lines.is_empty() {
            return self.height;
        }
        if !self.atomic.is_empty() {
            if self.atomic.len() >= 2 && self.atomic[1].bottom <= CONTENT_HEIGHT * 0.5 {
                return self.atomic[1].bottom;
            }
            return self.atomic[0].bottom;
        }
        if self.lines.len() >= 2 {
            return self.slice_bottom(0, 2);
        }
        self.height
    }
}

#[derive(Debug, Clone)]
struct LaidLine {
    x: f64,
    baseline: f64,
    top: f64,
    height: f64,
    width: f64,
    size: f32,
    text: String,
    spans: Vec<MdSpan>,
    glyphs: Vec<MdGlyph>,
    image: Option<std::sync::Arc<MdImage>>,
}

/// Breathing room above and below an image line.
const IMAGE_GAP: f64 = 4.0;

/// Whether an inline draws nothing: whitespace and line breaks.
fn inline_is_blank(inline: &Inline) -> bool {
    match inline {
        Inline::Text(text) => text.trim().is_empty(),
        Inline::Break => true,
        _ => false,
    }
}

#[derive(Debug, Clone)]
struct MdHeadingDown {
    title: String,
    level: u8,
    slug: String,
    rect: RectF,
}

fn flip_rect(rect: RectF, page_height: f64) -> RectF {
    RectF {
        x: rect.x,
        y: page_height - rect.y - rect.height,
        width: rect.width,
        height: rect.height,
    }
}

/// Block layout state: the shaping context, the fragment being built, and the
/// inherited indent, width, muting, and paragraph gap.
struct Layer<'a, 'f> {
    fonts: &'a mut MdFonts,
    frag: &'f mut Frag,
    indent: f64,
    width: f64,
    muted: bool,
    gap: f64,
    max_image_height: f64,
    images: &'a MdImages,
}

impl Layer<'_, '_> {
    fn cursor(&self) -> f64 {
        self.frag.height
    }

    fn base(&self) -> StyleBase {
        StyleBase {
            bold: false,
            color: if self.muted { MdInk::Muted } else { MdInk::Ink },
            mono: false,
        }
    }

    fn layout_block(&mut self, block: &Block, top_level: bool) {
        match block {
            Block::Heading { level, inlines } => self.layout_heading(*level, inlines, top_level),
            Block::Paragraph(inlines) => self.layout_paragraph(inlines),
            Block::Quote(blocks) => self.layout_quote(blocks, top_level),
            Block::List {
                ordered,
                start,
                items,
            } => {
                self.layout_list(*ordered, *start, items, top_level);
            }
            Block::Code { language: _, text } => self.layout_code(text, top_level),
            Block::Table {
                alignments,
                head,
                rows,
            } => self.layout_table(alignments, head, rows),
            Block::Rule => {
                let y = self.cursor() + RULE_TOP;
                self.frag.fills.push((
                    RectF {
                        x: self.indent,
                        y,
                        width: self.width,
                        height: 1.0,
                    },
                    MdInk::Rule,
                ));
                self.frag.height = y + 1.0 + RULE_BOTTOM;
                if top_level {
                    self.frag.keep_with_next = true;
                }
            }
            Block::Html(text) => {
                let base = StyleBase {
                    bold: false,
                    color: MdInk::Muted,
                    mono: true,
                };
                self.layout_text_runs(text, HTML_SIZE, base, self.gap);
            }
        }
    }

    fn layout_heading(&mut self, level: u8, inlines: &[Inline], top_level: bool) {
        let size = heading_size(level);
        let top_margin = if level == 1 {
            H1_TOP
        } else {
            OTHER_HEADING_TOP
        };
        let start = self.cursor() + top_margin;
        self.frag.height = start;
        let base = StyleBase {
            bold: true,
            color: if self.muted { MdInk::Muted } else { MdInk::Ink },
            mono: false,
        };
        let first_line = self.frag.lines.len();
        self.layout_runs(inlines, size, base, 0.0);
        let heading_rect = RectF {
            x: self.indent,
            y: start,
            width: self.width,
            height: self.frag.height - start,
        };
        if level <= 2 {
            let rule_y = self.frag.height + HEADING_RULE_PADDING - 1.0;
            self.frag.fills.push((
                RectF {
                    x: self.indent,
                    y: rule_y,
                    width: self.width,
                    height: 1.0,
                },
                MdInk::Rule,
            ));
            self.frag.height = rule_y + 1.0;
        }
        self.frag.height += HEADING_BOTTOM;
        let title = plain_text(inlines);
        self.frag.headings.push(MdHeadingDown {
            title: title.clone(),
            level,
            slug: slug(&title),
            rect: heading_rect,
        });
        for line in &mut self.frag.lines[first_line..] {
            for span in &mut line.spans {
                span.bold = true;
            }
        }
        if top_level {
            self.frag.keep_with_next = true;
        }
    }

    fn layout_quote(&mut self, blocks: &[Block], top_level: bool) {
        if top_level {
            self.frag.has_quote_box = true;
        }
        let start = self.cursor();
        self.frag.height = start + QUOTE_PAD_Y;
        let bar_x = self.indent;
        let inner_indent = self.indent + QUOTE_BAR + QUOTE_PADDING;
        let inner_width = self.width - (QUOTE_BAR + QUOTE_PADDING);
        let outer_indent = std::mem::replace(&mut self.indent, inner_indent);
        let outer_width = std::mem::replace(&mut self.width, inner_width.max(1.0));
        let outer_muted = std::mem::replace(&mut self.muted, true);
        let last_index = blocks.len().saturating_sub(1);
        for (index, block) in blocks.iter().enumerate() {
            let saved_gap = self.gap;
            if index == last_index {
                self.gap = 0.0;
            }
            self.layout_block(block, false);
            self.gap = saved_gap;
        }
        self.indent = outer_indent;
        self.width = outer_width;
        self.muted = outer_muted;
        // Trim any trailing block gap added by a nested non-paragraph block so
        // the quote bar's bottom padding matches its top padding.
        if let Some(last_line) = self.frag.lines.last() {
            let content_bottom = last_line.top + last_line.height;
            if self.frag.height > content_bottom && self.frag.fills.is_empty() {
                self.frag.height = content_bottom;
            }
        }
        self.frag.height += QUOTE_PAD_Y;
        self.frag.fills.push((
            RectF {
                x: bar_x,
                y: start,
                width: QUOTE_BAR,
                height: (self.frag.height - start).max(1.0),
            },
            MdInk::Rule,
        ));
        if top_level {
            self.frag.height += QUOTE_GAP;
        } else {
            self.frag.height += self.gap;
        }
    }

    fn layout_list(&mut self, ordered: bool, start: u64, items: &[Vec<Block>], top_level: bool) {
        for (index, item) in items.iter().enumerate() {
            let marker = if ordered {
                format!("{}. ", start.saturating_add(index as u64))
            } else {
                "• ".to_owned()
            };
            self.layout_list_item(&marker, item);
        }
        if top_level {
            self.frag.height += (LIST_GAP - TIGHT_PARAGRAPH_GAP).max(0.0);
        }
    }

    fn layout_list_item(&mut self, default_marker: &str, item: &[Block]) {
        let item_indent = self.indent;
        // If the item begins with a task-list marker (`- [ ]` or `- [x]`),
        // use the task checkbox as the item marker instead of drawing a
        // redundant bullet in front of it.
        let (marker_text, strip_leading_task) = match item.first() {
            Some(Block::Paragraph(inlines)) => match inlines.first() {
                Some(Inline::Task(checked)) => (
                    if *checked {
                        "\u{2611} ".to_owned()
                    } else {
                        "\u{2610} ".to_owned()
                    },
                    true,
                ),
                _ => (default_marker.to_owned(), false),
            },
            _ => (default_marker.to_owned(), false),
        };
        let marker_run = StyledRun {
            text: marker_text.clone(),
            bold: false,
            italic: false,
            strike: false,
            underline: false,
            color: if self.muted { MdInk::Muted } else { MdInk::Ink },
            bg: None,
            mono: false,
            link: None,
        };
        let mut families = LayerFamilies::from_fonts(self.fonts);
        let marker_shaped = shape_paragraph(
            &mut self.fonts.font_system,
            &mut families,
            std::slice::from_ref(&marker_run),
            BODY_SIZE,
            self.width.max(1.0) as f32,
        );
        let measured_marker = marker_shaped
            .first()
            .map(|run| {
                let glyph_end = run
                    .glyphs
                    .iter()
                    .map(|g| f64::from(g.x + g.w))
                    .fold(0.0_f64, f64::max);
                f64::from(run.width).max(glyph_end)
            })
            .unwrap_or(0.0);
        let hang = if measured_marker > 0.0 {
            (measured_marker + 4.0)
                .max(14.0)
                .min((self.width * 0.35).max(14.0))
        } else {
            LIST_INDENT
        };

        let mut first = true;
        for block in item {
            if first && let Block::Paragraph(inlines) = block {
                let content_inlines = if strip_leading_task && !inlines.is_empty() {
                    &inlines[1..]
                } else {
                    inlines.as_slice()
                };
                let content_runs = flatten_inlines(content_inlines, self.base());
                let content_width = (self.width - hang).max(1.0);
                let content_shaped = shape_paragraph(
                    &mut self.fonts.font_system,
                    &mut families,
                    &content_runs,
                    BODY_SIZE,
                    content_width as f32,
                );
                let mut y = self.cursor();
                if content_shaped.is_empty() {
                    for run in &marker_shaped {
                        let line = run.clone().into_line(item_indent, y, BODY_SIZE);
                        y += line.height;
                        self.frag.lines.push(line);
                    }
                } else {
                    for (line_idx, run) in content_shaped.into_iter().enumerate() {
                        if line_idx == 0
                            && let Some(m_run) = marker_shaped.first()
                        {
                            let m_bytes = m_run.text.len();
                            let mut combined_text = String::with_capacity(m_bytes + run.text.len());
                            combined_text.push_str(&m_run.text);
                            combined_text.push_str(&run.text);

                            let mut combined_spans = Vec::with_capacity(1 + run.spans.len());
                            for span in &m_run.spans {
                                combined_spans.push(span.clone());
                            }
                            for span in run.spans {
                                combined_spans.push(MdSpan {
                                    start: span.start + m_bytes,
                                    end: span.end + m_bytes,
                                    ..span
                                });
                            }

                            let mut combined_glyphs =
                                Vec::with_capacity(m_run.glyphs.len() + run.glyphs.len());
                            for glyph in &m_run.glyphs {
                                combined_glyphs.push(glyph.clone());
                            }
                            let hang_f32 = hang as f32;
                            for glyph in run.glyphs {
                                combined_glyphs.push(MdGlyph {
                                    start: glyph.start + m_bytes,
                                    end: glyph.end + m_bytes,
                                    x: glyph.x + hang_f32,
                                    w: glyph.w,
                                });
                            }
                            let combined = ShapedRun {
                                text: combined_text,
                                spans: combined_spans,
                                glyphs: combined_glyphs,
                                baseline: run.baseline.max(m_run.baseline),
                                top: run.top.min(m_run.top),
                                height: run.height.max(m_run.height),
                                width: hang_f32 + run.width,
                            };
                            let line = combined.into_line(item_indent, y, BODY_SIZE);
                            self.collect_link_runs(&line);
                            y += line.height;
                            self.frag.lines.push(line);
                        } else {
                            let line = run.into_line(item_indent + hang, y, BODY_SIZE);
                            self.collect_link_runs(&line);
                            y += line.height;
                            self.frag.lines.push(line);
                        }
                    }
                }
                self.frag.height = y + TIGHT_PARAGRAPH_GAP;
                first = false;
                continue;
            }
            if first {
                self.shape_runs(
                    vec![marker_run.clone()],
                    BODY_SIZE,
                    item_indent,
                    self.width,
                    0.0,
                );
                self.frag.height += TIGHT_PARAGRAPH_GAP;
                first = false;
            }
            let outer_indent = std::mem::replace(&mut self.indent, item_indent + hang);
            let nested_width = (self.width - hang).max(1.0);
            let outer_width = std::mem::replace(&mut self.width, nested_width);
            let outer_gap = std::mem::replace(&mut self.gap, TIGHT_PARAGRAPH_GAP);
            self.layout_block(block, false);
            self.indent = outer_indent;
            self.width = outer_width;
            self.gap = outer_gap;
        }
        if first {
            self.shape_runs(vec![marker_run], BODY_SIZE, item_indent, self.width, 0.0);
            self.frag.height += TIGHT_PARAGRAPH_GAP;
        }
    }

    fn layout_code(&mut self, text: &str, top_level: bool) {
        if top_level {
            self.frag.has_code_box = true;
        }
        let start = self.cursor() + CODE_TOP;
        self.frag.height = start + CODE_PAD_Y;
        let base = StyleBase {
            bold: false,
            color: if self.muted { MdInk::Muted } else { MdInk::Ink },
            mono: true,
        };
        let outer_indent = self.indent + CODE_PAD_X;
        let outer_width = (self.width - CODE_PAD_X * 2.0).max(1.0);
        let saved_indent = std::mem::replace(&mut self.indent, outer_indent);
        let saved_width = std::mem::replace(&mut self.width, outer_width);
        self.layout_text_runs(text, CODE_SIZE, base, 0.0);
        self.indent = saved_indent;
        self.width = saved_width;
        self.frag.height += CODE_PAD_Y;
        // Fills always paint beneath text, so order among fills only matters
        // where they overlap; the code background goes first.
        self.frag.fills.insert(
            0,
            (
                RectF {
                    x: saved_indent,
                    y: start,
                    width: saved_width,
                    height: self.frag.height - start,
                },
                MdInk::CodeBg,
            ),
        );
        self.frag.height += CODE_BOTTOM;
    }

    fn measure_column_widths(
        &mut self,
        columns: usize,
        head: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
    ) -> Vec<f64> {
        if columns <= 1 {
            return vec![self.width];
        }
        let mut families = LayerFamilies::from_fonts(self.fonts);
        let min_pad = CELL_PAD_X * 2.0 + 24.0;
        let mut natural = vec![min_pad; columns];
        let mut min_col = vec![min_pad.min(self.width / columns as f64); columns];
        let probe_width = (self.width * 2.0).max(1200.0) as f32;

        for column in 0..columns {
            // Measure the header cell and up to the two longest body cells in
            // this column to determine its natural unwrapped width.
            let mut candidates: Vec<(&[Inline], bool)> = Vec::with_capacity(3);
            if let Some(h) = head.get(column)
                && !h.is_empty()
            {
                candidates.push((h.as_slice(), true));
            }
            let mut body_cells: Vec<(usize, &[Inline])> = rows
                .iter()
                .filter_map(|row| row.get(column))
                .filter(|cell| !cell.is_empty())
                .map(|cell| (plain_text(cell).len(), cell.as_slice()))
                .collect();
            body_cells.sort_by_key(|cell| std::cmp::Reverse(cell.0));
            for (_, cell) in body_cells.into_iter().take(2) {
                candidates.push((cell, false));
            }
            for (inlines, is_header) in candidates {
                let base = StyleBase {
                    bold: is_header,
                    color: MdInk::Ink,
                    mono: false,
                };
                let runs = flatten_inlines(inlines, base);
                let shaped = shape_paragraph(
                    &mut self.fonts.font_system,
                    &mut families,
                    &runs,
                    TABLE_SIZE,
                    probe_width,
                );
                for run in &shaped {
                    let w = f64::from(run.width) + CELL_PAD_X * 2.0 + 2.0;
                    natural[column] = natural[column].max(w);
                    if is_header {
                        // Prefer keeping short header titles unwrapped.
                        min_col[column] = min_col[column].max(w.min(self.width * 0.35));
                    }
                }
            }
        }

        let total_natural: f64 = natural.iter().sum();
        if total_natural <= self.width {
            let scale = self.width / total_natural.max(1.0);
            return natural.into_iter().map(|w| w * scale).collect();
        }

        // Iterative water-filling: columns whose natural width is at most
        // their fair share get their exact natural width (so narrow label/status
        // columns never wrap and never waste space beyond what they need),
        // while wider prose/code columns share the remaining measure.
        let mut widths = vec![0.0_f64; columns];
        let mut locked = vec![false; columns];
        let mut remaining = self.width;
        let weights: Vec<f64> = natural
            .iter()
            .map(|w| w.min(self.width).max(min_pad).powf(0.60))
            .collect();

        for _ in 0..columns {
            let active_weight: f64 = (0..columns)
                .filter(|&c| !locked[c])
                .map(|c| weights[c])
                .sum();
            if active_weight <= 0.0 {
                break;
            }
            let active_count = locked.iter().filter(|&&l| !l).count().max(1);
            let equal_share = remaining / active_count as f64;
            let mut any_locked = false;
            for c in 0..columns {
                if locked[c] {
                    continue;
                }
                let weighted_share = remaining * (weights[c] / active_weight);
                let threshold = weighted_share.max(equal_share * 0.90);
                if natural[c] <= threshold {
                    widths[c] = natural[c];
                    remaining = (remaining - natural[c]).max(0.0);
                    locked[c] = true;
                    any_locked = true;
                }
            }
            if !any_locked {
                break;
            }
        }

        let active_weight: f64 = (0..columns)
            .filter(|&c| !locked[c])
            .map(|c| weights[c])
            .sum();
        if active_weight > 0.0 {
            for c in 0..columns {
                if !locked[c] {
                    widths[c] = (remaining * (weights[c] / active_weight)).max(min_col[c]);
                }
            }
        }

        let sum: f64 = widths.iter().sum();
        if sum > 0.0 {
            let scale = self.width / sum;
            for w in &mut widths {
                *w *= scale;
            }
        }
        widths
    }

    fn layout_table(
        &mut self,
        alignments: &[TableAlign],
        head: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
    ) {
        let columns = rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(head.len())
            .max(1);
        let column_widths = self.measure_column_widths(columns, head, rows);
        let mut column_offsets = Vec::with_capacity(columns + 1);
        let mut acc = 0.0;
        for w in &column_widths {
            column_offsets.push(acc);
            acc += *w;
        }
        column_offsets.push(self.width);

        let table_x = self.indent;
        let table_top = self.cursor();
        self.frag.table_box = Some((table_x, self.width));
        let mut atomic_rows: Vec<AtomicRow> = Vec::new();
        let min_row_height =
            f64::from(TABLE_SIZE * super::theme::LINE_HEIGHT_FACTOR) + CELL_PAD_Y * 2.0;

        let mut layout_row = |cells: &[Vec<Inline>], header: bool, layer: &mut Layer<'_, '_>| {
            let row_start_line = layer.frag.lines.len();
            let row_top = layer.cursor();
            let mut cell_lines: Vec<Vec<LaidLine>> = Vec::new();
            let mut row_height: f64 = 0.0;
            for column in 0..columns {
                let col_width = column_widths[column];
                let col_offset = column_offsets[column];
                let inlines: Vec<Inline> = cells.get(column).map_or_else(
                    || vec![Inline::Text(String::new())],
                    |cell| {
                        if cell.is_empty() {
                            vec![Inline::Text(String::new())]
                        } else {
                            cell.clone()
                        }
                    },
                );
                let base = StyleBase {
                    bold: header,
                    color: layer.base().color,
                    mono: false,
                };
                let runs = flatten_inlines(&inlines, base);
                let mut families = LayerFamilies::from_fonts(layer.fonts);
                let shaped = shape_paragraph(
                    &mut layer.fonts.font_system,
                    &mut families,
                    &runs,
                    TABLE_SIZE,
                    (col_width - CELL_PAD_X * 2.0).max(1.0) as f32,
                );
                let align = alignments.get(column).copied().unwrap_or(TableAlign::Left);
                let cell_x = table_x + col_offset + CELL_PAD_X;
                let inner = (col_width - CELL_PAD_X * 2.0).max(0.0);
                let mut lines = Vec::new();
                let mut y = row_top + CELL_PAD_Y;
                for run in shaped {
                    let run_width = f64::from(run.width);
                    let offset = match align {
                        TableAlign::Left => 0.0,
                        TableAlign::Center => ((inner - run_width) / 2.0).max(0.0),
                        TableAlign::Right => (inner - run_width).max(0.0),
                    };
                    let line = run.into_line(cell_x + offset, y, TABLE_SIZE);
                    layer.collect_link_runs(&line);
                    y += line.height;
                    lines.push(line);
                }
                row_height = row_height.max(y - row_top + CELL_PAD_Y);
                cell_lines.push(lines);
            }
            row_height = row_height.max(min_row_height);
            for lines in &cell_lines {
                layer.frag.lines.extend(lines.iter().cloned());
            }
            layer.frag.height = row_top + row_height;
            if header {
                layer.frag.fills.push((
                    RectF {
                        x: table_x,
                        y: row_top,
                        width: layer.width,
                        height: row_height,
                    },
                    MdInk::TableHeaderBg,
                ));
            }
            atomic_rows.push(AtomicRow {
                start_line: row_start_line,
                end_line: layer.frag.lines.len(),
                top: row_top,
                bottom: row_top + row_height,
            });
        };

        if !head.is_empty() {
            layout_row(head, true, self);
        }
        for row in rows {
            layout_row(row, false, self);
        }

        // Grid: outer top/left plus per-cell right/bottom.
        let table_bottom = self.cursor();
        let mut grid: Vec<(RectF, MdInk)> = Vec::new();
        grid.push((
            RectF {
                x: table_x,
                y: table_top,
                width: self.width,
                height: 1.0,
            },
            MdInk::Rule,
        ));
        grid.push((
            RectF {
                x: table_x,
                y: table_top,
                width: 1.0,
                height: table_bottom - table_top,
            },
            MdInk::Rule,
        ));
        for row in &atomic_rows {
            for column in 0..columns {
                grid.push((
                    RectF {
                        x: table_x + column_offsets[column + 1] - 1.0,
                        y: row.top,
                        width: 1.0,
                        height: row.bottom - row.top,
                    },
                    MdInk::Rule,
                ));
            }
            grid.push((
                RectF {
                    x: table_x,
                    y: row.bottom - 1.0,
                    width: self.width,
                    height: 1.0,
                },
                MdInk::Rule,
            ));
        }
        // Grid paints beneath text and header fills.
        grid.extend(std::mem::take(&mut self.frag.fills));
        self.frag.fills = grid;
        self.frag.atomic.extend(atomic_rows);
        self.frag.height += TABLE_GAP;
    }

    /// A paragraph, with each image that decoded set on its own line at its
    /// own size (no wider than the measure) and the text around it flowing
    /// as usual. An image that did not decode keeps the WPF fallback: its
    /// alt text, muted and italic, inline.
    fn layout_paragraph(&mut self, inlines: &[Inline]) {
        let mut text: Vec<Inline> = Vec::new();
        let mut placed_image = false;
        for inline in inlines {
            let Some((image, link)) = self.decoded_image(inline) else {
                text.push(inline.clone());
                continue;
            };
            let pending = std::mem::take(&mut text);
            if pending.iter().any(|inline| !inline_is_blank(inline)) {
                self.layout_runs(&pending, BODY_SIZE, self.base(), TIGHT_PARAGRAPH_GAP);
            }
            self.layout_image(image, link);
            placed_image = true;
        }
        if !placed_image {
            self.layout_runs(&text, BODY_SIZE, self.base(), self.gap);
            return;
        }
        if text.iter().any(|inline| !inline_is_blank(inline)) {
            self.layout_runs(&text, BODY_SIZE, self.base(), self.gap);
        } else {
            self.frag.height += self.gap;
        }
    }

    /// The decoded image an inline stands for, and the link around it when
    /// the image is the whole of a link (`[![badge](b.png)](url)`).
    fn decoded_image(&self, inline: &Inline) -> Option<(std::sync::Arc<MdImage>, Option<MdLink>)> {
        match inline {
            Inline::Image { url, .. } => self.images.get(url).cloned().map(|image| (image, None)),
            Inline::Link { url, children, .. } => {
                let mut meaningful = children.iter().filter(|child| !inline_is_blank(child));
                let only = meaningful.next()?;
                if meaningful.next().is_some() {
                    return None;
                }
                let Inline::Image { url: source, .. } = only else {
                    return None;
                };
                let image = self.images.get(source).cloned()?;
                Some((image, Some(MdLink::from_url(url))))
            }
            _ => None,
        }
    }

    /// Place one image on a line of its own at the cursor. Its natural size
    /// is its pixel size at 96 dpi, as the WPF viewer drew it; it shrinks to
    /// the measure and to [`Layer::max_image_height`], never grows.
    fn layout_image(&mut self, image: std::sync::Arc<MdImage>, link: Option<MdLink>) {
        let natural_width = f64::from(image.width.max(1));
        let natural_height = f64::from(image.height.max(1));
        let scale = (self.width / natural_width)
            .min(self.max_image_height / natural_height)
            .min(1.0);
        let width = (natural_width * scale).max(1.0);
        let height = (natural_height * scale).max(1.0);
        let top = self.cursor() + IMAGE_GAP;
        if let Some(link) = link {
            self.frag.links.push((
                RectF {
                    x: self.indent,
                    y: top,
                    width,
                    height,
                },
                link,
            ));
        }
        self.frag.lines.push(LaidLine {
            x: self.indent,
            baseline: top + height,
            top,
            height,
            width,
            size: BODY_SIZE,
            text: String::new(),
            spans: Vec::new(),
            glyphs: Vec::new(),
            image: Some(image),
        });
        self.frag.height = top + height + IMAGE_GAP;
    }

    /// Shape inline runs into laid lines at the cursor, then advance by the
    /// text height plus `gap`.
    fn layout_runs(&mut self, inlines: &[Inline], size: f32, base: StyleBase, gap: f64) {
        let runs = flatten_inlines(inlines, base);
        self.shape_runs(runs, size, self.indent, self.width, gap);
    }

    /// Shape literal text (code, HTML) with a uniform base style.
    fn layout_text_runs(&mut self, text: &str, size: f32, base: StyleBase, gap: f64) {
        let runs = vec![StyledRun {
            text: text.to_owned(),
            bold: base.bold,
            italic: false,
            strike: false,
            underline: false,
            color: base.color,
            bg: None,
            mono: base.mono,
            link: None,
        }];
        self.shape_runs(runs, size, self.indent, self.width, gap);
    }

    fn shape_runs(&mut self, runs: Vec<StyledRun>, size: f32, x: f64, width: f64, gap: f64) {
        // Families clone out first: the `Attrs` borrows below must not alias
        // the font-system borrow.
        let mut families = LayerFamilies::from_fonts(self.fonts);
        let shaped = shape_paragraph(
            &mut self.fonts.font_system,
            &mut families,
            &runs,
            size,
            width.max(1.0) as f32,
        );
        let mut y = self.cursor();
        for run in shaped {
            let line = run.into_line(x, y, size);
            self.collect_link_runs(&line);
            y += line.height;
            self.frag.lines.push(line);
        }
        self.frag.height = y + gap;
    }

    /// Record clickable regions for the link spans of a laid line.
    fn collect_link_runs(&mut self, line: &LaidLine) {
        for span in &line.spans {
            let Some(link) = span.link.clone() else {
                continue;
            };
            let mut x0 = f64::MAX;
            let mut x1 = f64::MIN;
            for glyph in &line.glyphs {
                if glyph.end > span.start && glyph.start < span.end {
                    x0 = x0.min(line.x + f64::from(glyph.x));
                    x1 = x1.max(line.x + f64::from(glyph.x + glyph.w));
                }
            }
            if x0 <= x1 {
                self.frag.links.push((
                    RectF {
                        x: x0,
                        y: line.top,
                        width: (x1 - x0).max(1.0),
                        height: line.height,
                    },
                    link,
                ));
            }
        }
    }
}

/// The family names a shaping call needs, cloned out of [`MdFonts`] so the
/// `Attrs` borrows below never alias the font-system borrow.
struct LayerFamilies {
    families: crate::text::fonts::EmbeddedFamilies,
}

impl LayerFamilies {
    fn from_fonts(fonts: &MdFonts) -> Self {
        Self {
            families: fonts.families.clone(),
        }
    }
}

/// One shaped run: a wrapped visual line with run-relative byte offsets.
#[derive(Clone)]
struct ShapedRun {
    text: String,
    spans: Vec<MdSpan>,
    glyphs: Vec<MdGlyph>,
    baseline: f32,
    top: f32,
    height: f32,
    width: f32,
}

impl ShapedRun {
    fn into_line(self, x: f64, y: f64, size: f32) -> LaidLine {
        LaidLine {
            x,
            baseline: y + f64::from(self.baseline - self.top),
            top: y,
            height: f64::from(self.height),
            width: f64::from(self.width),
            size,
            text: self.text,
            spans: self.spans,
            glyphs: self.glyphs,
            image: None,
        }
    }
}

/// Shape style runs into wrapped visual lines. Colors resolve against the
/// light palette: ink never affects metrics, and the raster pass re-resolves
/// every span against the tile's own palette.
fn shape_paragraph(
    font_system: &mut FontSystem,
    families: &mut LayerFamilies,
    runs: &[StyledRun],
    size: f32,
    width: f32,
) -> Vec<ShapedRun> {
    let full: String = runs.iter().map(|run| run.text.as_str()).collect();
    if full.is_empty() {
        return Vec::new();
    }
    let mut spans: Vec<(&str, Attrs<'_>)> = Vec::new();
    let mut line_spans: Vec<MdSpan> = Vec::new();
    let mut offset = 0usize;
    for run in runs {
        let family = families.families.select(run.mono, run.bold, run.italic);
        let attrs = Attrs::new()
            .family(match family {
                Some(name) => Family::Name(name),
                None if run.mono => Family::Monospace,
                None => Family::SansSerif,
            })
            .weight(if run.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            })
            .style(if run.italic {
                Style::Italic
            } else {
                Style::Normal
            });
        spans.push((run.text.as_str(), attrs));
        let end = offset + run.text.len();
        line_spans.push(MdSpan {
            start: offset,
            end,
            bold: run.bold,
            italic: run.italic,
            strike: run.strike,
            underline: run.underline,
            color: run.color,
            bg: run.bg,
            mono: run.mono,
            link: run.link.clone(),
        });
        offset = end;
    }

    let metrics = Metrics::new(size, size * super::theme::LINE_HEIGHT_FACTOR);
    let mut buffer = Buffer::new(font_system, metrics);
    {
        let mut borrowed = buffer.borrow_with(font_system);
        borrowed.set_size(Some(width), None);
        let default = Attrs::new();
        borrowed.set_rich_text(spans, &default, Shaping::Advanced, None);
        borrowed.shape_until_scroll(true);
    }
    // BufferLine byte offsets in `full`: rich text splits lines exactly at
    // `\n`, and glyph cluster indices restart at each line.
    let mut line_starts = vec![0usize];
    for (index, _) in full.match_indices('\n') {
        line_starts.push(index + 1);
    }
    let mut shaped = Vec::new();
    for run in buffer.layout_runs() {
        // `LayoutRun.text` is the whole buffer line, not the run's fragment:
        // the visible portion is exactly what the run's glyphs cover.
        if run.glyphs.is_empty() {
            // Preserve intentional blank lines inside multi-line blocks (such
            // as blank lines between functions in a code block).
            if line_starts.len() > 1 {
                shaped.push(ShapedRun {
                    text: String::new(),
                    spans: Vec::new(),
                    glyphs: Vec::new(),
                    baseline: run.line_y,
                    top: run.line_top,
                    height: run.line_height,
                    width: 0.0,
                });
            }
            continue;
        }
        let base = run
            .glyphs
            .iter()
            .map(|glyph| glyph.start)
            .min()
            .unwrap_or(0);
        let end = run
            .glyphs
            .iter()
            .map(|glyph| glyph.end)
            .max()
            .unwrap_or(base);
        let line_base = line_starts.get(run.line_i).copied().unwrap_or(0);
        let abs_base = line_base + base;
        let abs_end = line_base + end;
        let Some(text) = full.get(abs_base..abs_end) else {
            continue;
        };
        let mut glyphs = Vec::with_capacity(run.glyphs.len());
        for glyph in run.glyphs {
            glyphs.push(MdGlyph {
                start: glyph.start.saturating_sub(base),
                end: glyph.end.saturating_sub(base),
                x: glyph.x,
                w: glyph.w,
            });
        }
        let mut run_spans = Vec::new();
        for span in &line_spans {
            if span.end > abs_base && span.start < abs_end {
                run_spans.push(MdSpan {
                    start: span.start.saturating_sub(abs_base),
                    end: span.end.min(abs_end).saturating_sub(abs_base),
                    ..span.clone()
                });
            }
        }
        shaped.push(ShapedRun {
            text: text.to_owned(),
            spans: run_spans,
            glyphs,
            baseline: run.line_y,
            top: run.line_top,
            height: run.line_height,
            width: run.line_w,
        });
    }
    shaped
}

/// Minimum height after `frags[index]` that must also fit on the current page
/// so a `keep_with_next` chain (headings/rules) is never orphaned at the bottom
/// of a page before the following content block starts.
fn keep_next_required(frags: &[Frag], index: usize) -> f64 {
    if !frags[index].keep_with_next {
        return 0.0;
    }
    let mut required = 0.0;
    let mut cursor = index + 1;
    while let Some(next) = frags.get(cursor) {
        if next.keep_with_next {
            required += next.height;
            cursor += 1;
        } else {
            required += next.min_initial_height();
            break;
        }
    }
    required.min(CONTENT_HEIGHT * 0.65)
}

/// Paginate fragments into y-up pages.
fn paginate(frags: Vec<Frag>) -> Vec<MdPage> {
    let mut pages: Vec<MdPage> = Vec::new();
    let mut current = MdPageDown::default();
    let mut index = 0;
    while index < frags.len() {
        let frag = &frags[index];
        let remaining = current.remaining_height();
        let lead = if current.is_empty() {
            frag.leading_offset()
        } else {
            0.0
        };
        let effective_height = (frag.height - lead).max(0.0);
        let keep_next_extra = keep_next_required(&frags, index);

        if effective_height + keep_next_extra <= remaining {
            current.push_frag(index, frag, 0, frag.lines.len());
            index += 1;
            continue;
        }

        // A heading or rule whose keep-with-next lookahead does not fit on a
        // non-empty page moves whole to the top of the next page.
        if frag.keep_with_next && !current.is_empty() {
            pages.push(current.finish(PAGE_WIDTH, PAGE_HEIGHT));
            current = MdPageDown::default();
            continue;
        }

        if frag.lines.is_empty() {
            if !current.is_empty() && effective_height > remaining {
                pages.push(current.finish(PAGE_WIDTH, PAGE_HEIGHT));
                current = MdPageDown::default();
            }
            current.push_frag(index, frag, 0, 0);
            index += 1;
            continue;
        }

        // Flow splittable content blocks across the remaining space of the
        // current page before breaking to a new page, provided at least a
        // valid initial slice (no 1-line orphan or lone table header) fits.
        if !current.is_empty() {
            let first_end = split_end(frag, 0, remaining, false);
            if first_end == 0 {
                pages.push(current.finish(PAGE_WIDTH, PAGE_HEIGHT));
                current = MdPageDown::default();
                continue;
            }
        }

        let mut start = 0;
        while start < frag.lines.len() {
            let room = current.remaining_height();
            let end = split_end(frag, start, room, current.is_empty());
            if end <= start {
                pages.push(current.finish(PAGE_WIDTH, PAGE_HEIGHT));
                current = MdPageDown::default();
                continue;
            }
            current.push_frag(index, frag, start, end);
            start = end;
            if start < frag.lines.len() {
                pages.push(current.finish(PAGE_WIDTH, PAGE_HEIGHT));
                current = MdPageDown::default();
            }
        }
        index += 1;
    }
    if !current.is_empty() {
        pages.push(current.finish(PAGE_WIDTH, PAGE_HEIGHT));
    }
    if pages.is_empty() {
        pages.push(MdPage {
            width: PAGE_WIDTH,
            height: PAGE_HEIGHT,
            ..MdPage::default()
        });
    }
    pages
}

/// Lay fragments into one continuous column and cut it into strips.
///
/// Nothing moves: every fragment sits exactly where the one before it ended,
/// with no keep-with-next, widow or page-break rules, because nobody will
/// ever see a page. The strips exist only for the viewer's per-page compile,
/// search and tile caches. A cut is made only where no line (text or image)
/// straddles it, so each line belongs to exactly one strip; fills such as
/// code backgrounds and quote bars are clipped at the cut and continue on
/// the next strip, which the viewer places edge to edge.
fn paginate_continuous(frags: &[Frag], page_width: f64) -> Vec<MdPage> {
    // Fragment origins in the column, collapsing the first one's lead the way
    // a fresh page does.
    let mut origins = Vec::with_capacity(frags.len());
    let mut cursor = REFLOW_MARGIN_Y;
    for (index, frag) in frags.iter().enumerate() {
        let lead = if index == 0 {
            frag.leading_offset()
        } else {
            0.0
        };
        let origin = cursor - lead;
        origins.push(origin);
        cursor = origin + frag.height;
    }
    let total = (cursor + REFLOW_MARGIN_Y).max(REFLOW_MARGIN_Y * 2.0);

    // Where the column may be cut: at the top of a line that no earlier line
    // still overlaps.
    let mut spans: Vec<(f64, f64)> = frags
        .iter()
        .zip(&origins)
        .flat_map(|(frag, origin)| {
            frag.lines
                .iter()
                .map(move |line| (origin + line.top, origin + line.top + line.height))
        })
        .collect();
    spans.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut cuts = vec![0.0];
    let mut reach = f64::NEG_INFINITY;
    for (top, bottom) in spans {
        let last = cuts.last().copied().unwrap_or(0.0);
        if reach <= top + 0.01 && top - last >= REFLOW_STRIP_HEIGHT && total - top > 1.0 {
            cuts.push(top);
        }
        reach = reach.max(bottom);
    }
    cuts.push(total);

    // A column y as a reading position: block index plus fraction.
    let position_at = |y: f64| -> f64 {
        if frags.is_empty() {
            return 0.0;
        }
        let index = origins
            .partition_point(|origin| *origin <= y)
            .saturating_sub(1);
        let height = frags[index].height.max(1.0);
        index as f64 + ((y - origins[index]) / height).clamp(0.0, 1.0)
    };

    let mut pages = Vec::with_capacity(cuts.len() - 1);
    for window in cuts.windows(2) {
        let (top, bottom) = (window[0], window[1]);
        let mut strip = MdPageDown::default();
        for (frag, origin) in frags.iter().zip(&origins) {
            if origin + frag.height < top {
                continue;
            }
            if *origin > bottom {
                break;
            }
            let dy = origin - top;
            for line in &frag.lines {
                let line_top = origin + line.top;
                if line_top >= top && line_top < bottom {
                    let mut moved = line.clone();
                    moved.top += dy;
                    moved.baseline += dy;
                    strip.lines.push(moved);
                }
            }
            let column = |rect: RectF| RectF {
                y: rect.y + origin,
                ..rect
            };
            for (rect, ink) in &frag.fills {
                if let Some(clipped) = clip_vertical(column(*rect), top, bottom, -top) {
                    strip.fills.push((clipped, *ink));
                }
            }
            for (rect, link) in &frag.links {
                if let Some(clipped) = clip_vertical(column(*rect), top, bottom, -top) {
                    strip.links.push((clipped, link.clone()));
                }
            }
            for heading in &frag.headings {
                let heading_top = origin + heading.rect.y;
                if heading_top >= top && heading_top < bottom {
                    strip.headings.push(MdHeadingDown {
                        title: heading.title.clone(),
                        level: heading.level,
                        slug: heading.slug.clone(),
                        rect: RectF {
                            y: heading_top - top,
                            ..heading.rect
                        },
                    });
                }
            }
        }
        strip.start_position = Some(position_at(top));
        strip.end_position = position_at(bottom);
        pages.push(strip.finish(page_width, bottom - top));
    }
    pages
}

/// Last line index (exclusive) of `frag` starting at `start` that fits in
/// `room`, honoring atomic table rows and widow/orphan constraints. Returns
/// `start` (0 when `start == 0`) if `!page_is_empty` and not even the minimum
/// initial chunk fits.
fn split_end(frag: &Frag, start: usize, room: f64, page_is_empty: bool) -> usize {
    if !frag.atomic.is_empty() {
        let Some(first_row_idx) = frag.atomic.iter().position(|r| r.start_line >= start) else {
            return frag.lines.len();
        };
        let base_y = frag.slice_top(start, page_is_empty);
        let mut last_fit_row: Option<usize> = None;
        for (idx, row) in frag.atomic.iter().enumerate().skip(first_row_idx) {
            if row.bottom - base_y <= room {
                last_fit_row = Some(idx);
            } else {
                break;
            }
        }
        if start == 0 && !page_is_empty {
            let min_row_idx = if frag.atomic.len() >= 2
                && frag.atomic[1].bottom - base_y <= CONTENT_HEIGHT * 0.5
            {
                1
            } else {
                0
            };
            match last_fit_row {
                Some(idx) if idx >= min_row_idx => return frag.atomic[idx].end_line,
                _ => return 0,
            }
        }
        if let Some(idx) = last_fit_row {
            return frag.atomic[idx].end_line;
        }
        if !page_is_empty {
            return start;
        }
        // Even a single atomic row on a fresh page is taller than CONTENT_HEIGHT;
        // advance by that row (or fall through if needed).
        return frag.atomic[first_row_idx].end_line.max(start + 1);
    }

    let base_y = frag.slice_top(start, page_is_empty);
    let split_pad = if frag.has_code_box {
        CODE_PAD_Y
    } else if frag.has_quote_box {
        QUOTE_PAD_Y
    } else {
        0.0
    };
    let mut end = start;
    for (line_index, line) in frag.lines.iter().enumerate().skip(start) {
        let extra_pad = if line_index + 1 < frag.lines.len() {
            split_pad
        } else {
            0.0
        };
        if line.top + line.height + extra_pad - base_y > room {
            break;
        }
        end = line_index + 1;
    }

    let remaining_lines = frag.lines.len().saturating_sub(start);
    let placed = end.saturating_sub(start);
    if !page_is_empty {
        let min_orphan = if remaining_lines >= 2 { 2 } else { 1 };
        if placed < min_orphan {
            return start;
        }
    } else if placed == 0 && start < frag.lines.len() {
        end = start + 1;
    }

    // Widow prevention: avoid leaving a single line of a multi-line block at
    // the top of the next page when the current slice holds 3+ lines.
    if end < frag.lines.len() && frag.lines.len() - end == 1 && end.saturating_sub(start) >= 3 {
        end -= 1;
    }

    end
}

/// A page under construction in y-down coordinates.
#[derive(Debug, Default)]
struct MdPageDown {
    lines: Vec<LaidLine>,
    fills: Vec<(RectF, MdInk)>,
    links: Vec<(RectF, MdLink)>,
    headings: Vec<MdHeadingDown>,
    height: f64,
    /// Reading positions of the first and last content placed.
    start_position: Option<f64>,
    end_position: f64,
}

impl MdPageDown {
    fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.fills.is_empty()
    }

    fn remaining_height(&self) -> f64 {
        if self.is_empty() {
            CONTENT_HEIGHT
        } else {
            (MARGIN_Y + CONTENT_HEIGHT - self.height).max(0.0)
        }
    }

    /// Append fragment lines `[start, end)` at the cursor, clipping fills,
    /// links, and headings to the kept slice range. Line-less fragments
    /// (rules) carry only fills and are placed whole.
    fn push_frag(&mut self, index: usize, frag: &Frag, start: usize, end: usize) {
        let page_was_empty = self.is_empty();
        let (from, to) = if frag.lines.is_empty() || (start == 0 && end >= frag.lines.len()) {
            (0.0, 1.0)
        } else {
            let height = frag.height.max(1.0);
            (
                (frag.slice_top(start, page_was_empty) / height).clamp(0.0, 1.0),
                (frag.slice_bottom(start, end.min(frag.lines.len())) / height).clamp(0.0, 1.0),
            )
        };
        self.start_position.get_or_insert(index as f64 + from);
        self.end_position = index as f64 + to;
        let origin = self.height_or_top();
        if frag.lines.is_empty() {
            let lead = if page_was_empty {
                frag.leading_offset()
            } else {
                0.0
            };
            let dy = origin - lead;
            for (rect, ink) in &frag.fills {
                self.fills.push((shift_rect(*rect, dy), *ink));
            }
            for (rect, link) in &frag.links {
                self.links.push((shift_rect(*rect, dy), link.clone()));
            }
            for heading in &frag.headings {
                self.headings.push(MdHeadingDown {
                    title: heading.title.clone(),
                    level: heading.level,
                    slug: heading.slug.clone(),
                    rect: shift_rect(heading.rect, dy),
                });
            }
            self.height = origin + (frag.height - lead).max(0.0);
            return;
        }
        if start >= end {
            return;
        }
        let end = end.min(frag.lines.len());
        let whole = start == 0 && end == frag.lines.len();
        let slice_top = frag.slice_top(start, page_was_empty);
        let slice_bottom = frag.slice_bottom(start, end);
        let dy = origin - slice_top;
        for line in &frag.lines[start..end] {
            let mut moved = line.clone();
            moved.top += dy;
            moved.baseline += dy;
            self.lines.push(moved);
        }
        if whole {
            for (rect, ink) in &frag.fills {
                self.fills.push((shift_rect(*rect, dy), *ink));
            }
            for (rect, link) in &frag.links {
                self.links.push((shift_rect(*rect, dy), link.clone()));
            }
            for heading in &frag.headings {
                self.headings.push(MdHeadingDown {
                    title: heading.title.clone(),
                    level: heading.level,
                    slug: heading.slug.clone(),
                    rect: shift_rect(heading.rect, dy),
                });
            }
            self.height = origin + (slice_bottom - slice_top).max(0.0);
            return;
        }
        if start > 0
            && let Some((table_x, table_width)) = frag.table_box
        {
            self.fills.push((
                RectF {
                    x: table_x,
                    y: origin,
                    width: table_width,
                    height: 1.0,
                },
                MdInk::Rule,
            ));
        }
        for (rect, ink) in &frag.fills {
            if let Some(clipped) = clip_vertical(*rect, slice_top, slice_bottom, dy) {
                self.fills.push((clipped, *ink));
            }
        }
        for (rect, link) in &frag.links {
            if let Some(clipped) = clip_vertical(*rect, slice_top, slice_bottom, dy) {
                self.links.push((clipped, link.clone()));
            }
        }
        for heading in &frag.headings {
            if let Some(clipped) = clip_vertical(heading.rect, slice_top, slice_bottom, dy) {
                self.headings.push(MdHeadingDown {
                    title: heading.title.clone(),
                    level: heading.level,
                    slug: heading.slug.clone(),
                    rect: clipped,
                });
            }
        }
        self.height = origin + (slice_bottom - slice_top).max(0.0);
    }

    fn height_or_top(&self) -> f64 {
        if self.is_empty() {
            MARGIN_Y
        } else {
            self.height
        }
    }

    fn finish(self, page_width: f64, page_height: f64) -> MdPage {
        // Edge flips, not box flips: a y-down top edge T becomes the y-up top
        // edge page_height - T (larger y is higher in y-up). RectF fills below
        // keep the codebase convention where RectF.y is the y-up bottom edge.
        let flip_line = |line: LaidLine| MdLine {
            x: line.x,
            baseline: page_height - line.baseline,
            top: page_height - line.top,
            height: line.height,
            width: line.width,
            size: line.size,
            text: line.text,
            spans: line.spans,
            glyphs: line.glyphs,
            image: line.image,
        };
        let start_position = self.start_position.unwrap_or(self.end_position);
        MdPage {
            width: page_width,
            height: page_height,
            start_position,
            end_position: self.end_position.max(start_position),
            lines: self.lines.into_iter().map(flip_line).collect(),
            fills: self
                .fills
                .into_iter()
                .map(|(rect, ink)| (flip_rect(rect, page_height), ink))
                .collect(),
            links: self
                .links
                .into_iter()
                .map(|(rect, link)| (flip_rect(rect, page_height), link))
                .collect(),
            headings: self
                .headings
                .into_iter()
                .map(|heading| MdHeading {
                    title: heading.title,
                    level: heading.level,
                    slug: heading.slug,
                    rect: flip_rect(heading.rect, page_height),
                })
                .collect(),
        }
    }
}

/// Shift a y-down rect from fragment coordinates to page coordinates.
fn shift_rect(rect: RectF, origin: f64) -> RectF {
    RectF {
        x: rect.x,
        y: rect.y + origin,
        width: rect.width,
        height: rect.height,
    }
}

/// Clip a y-down rect to `[top, bottom)` and shift it by `dy`.
fn clip_vertical(rect: RectF, top: f64, bottom: f64, dy: f64) -> Option<RectF> {
    let y0 = rect.y.max(top);
    let y1 = (rect.y + rect.height).min(bottom);
    if y1 <= y0 {
        return None;
    }
    Some(RectF {
        x: rect.x,
        y: y0 + dy,
        width: rect.width,
        height: y1 - y0,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::super::model::parse_markdown;
    use super::*;

    fn laid(source: &str) -> Vec<MdPage> {
        let mut fonts = MdFonts::new();
        layout_document(&mut fonts, &parse_markdown(source))
    }

    /// Parallel layout is a scheduling detail: pages, lines, glyph
    /// positions, links and headings must be byte-identical to the
    /// sequential layout whatever the thread count, and stable across runs.
    #[test]
    fn parallel_layout_is_identical_to_sequential_layout() {
        let mut source = String::from("# Long\n\n");
        for block in 0..160 {
            match block % 5 {
                0 => source.push_str(&format!("## Section {block}\n\n")),
                1 => source.push_str("- one *two* `three`\n- four [five](#long)\n\n"),
                2 => source.push_str("| a | b |\n|---|---|\n| 1 | 2 |\n\n"),
                3 => source.push_str("> quoted text that wraps across the measure more than once, surely\n\n"),
                _ => source.push_str(&format!(
                    "Paragraph {block} of the long document, with enough words to wrap onto a second line of the page.\n\n"
                )),
            }
        }
        let blocks = parse_markdown(&source);
        assert!(blocks.len() >= PARALLEL_MIN_BLOCKS);
        let mut fonts = MdFonts::new();
        let images = MdImages::new();
        let frame = Frame::new(MdFlow::Pages, &images);
        let sequential = paginate(layout_blocks_with(&mut fonts, &blocks, 1, &frame));
        let parallel = paginate(layout_blocks_with(&mut fonts, &blocks, 4, &frame));
        let again = paginate(layout_blocks_with(&mut fonts, &blocks, 3, &frame));
        assert_eq!(sequential.len(), parallel.len());
        assert_eq!(format!("{sequential:?}"), format!("{parallel:?}"));
        assert_eq!(format!("{sequential:?}"), format!("{again:?}"));
    }

    #[test]
    fn a_short_document_fits_on_one_page_with_an_outline() {
        let pages = laid("# Title\n\nHello *world*.\n");
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].headings.len(), 1);
        assert_eq!(pages[0].headings[0].title, "Title");
        assert_eq!(pages[0].headings[0].slug, "title");
        let text: String = pages[0]
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Title"), "heading text laid out: {text:?}");
        assert!(text.contains("Hello"), "paragraph text laid out: {text:?}");
    }

    #[test]
    fn long_documents_paginate() {
        let mut source = String::new();
        for index in 0..400 {
            source.push_str(&format!("Paragraph {index} with enough words to wrap across the page width several times over.\n\n"));
        }
        let pages = laid(&source);
        assert!(
            pages.len() > 3,
            "expected several pages, got {}",
            pages.len()
        );
        for page in &pages {
            assert!(!page.lines.is_empty(), "no page may be empty");
        }
    }

    #[test]
    fn links_and_code_survive_layout() {
        let pages = laid("[click](https://example.com/) and `code`.\n\n```rust\nlet x = 1;\n```\n");
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].links.len(), 1);
        assert!(matches!(
            &pages[0].links[0].1,
            MdLink::External(url) if url == "https://example.com/"
        ));
        assert!(
            pages[0].fills.iter().any(|(_, ink)| *ink == MdInk::CodeBg),
            "code block background fill present"
        );
    }

    #[test]
    fn tables_lay_out_with_grid_and_header() {
        let pages = laid("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n");
        assert_eq!(pages.len(), 1);
        assert!(
            pages[0]
                .fills
                .iter()
                .any(|(_, ink)| *ink == MdInk::TableHeaderBg),
            "header background present"
        );
        let rules = pages[0]
            .fills
            .iter()
            .filter(|(_, ink)| *ink == MdInk::Rule)
            .count();
        assert!(rules >= 6, "grid lines present, got {rules}");
    }

    #[test]
    fn wrapped_lines_partition_the_paragraph_without_duplication() {
        // `LayoutRun.text` is the whole buffer line, not the run fragment;
        // slicing it blindly repeats the full text on every wrapped line.
        let source = "Note: kitty already copied (`~/.config/kitty/` populated, matches old). No files copied by this survey.";
        let pages = laid(&format!("{source}\n"));
        assert_eq!(pages.len(), 1);
        let lines = &pages[0].lines;
        assert!(
            lines.len() >= 2,
            "the paragraph must wrap, got {} line(s)",
            lines.len()
        );
        for line in lines {
            assert!(
                line.text.len() < source.len(),
                "no wrapped line may carry the full paragraph: {:?}",
                line.text
            );
            for span in &line.spans {
                assert!(
                    span.end <= line.text.len(),
                    "span {span:?} exceeds {:?}",
                    line.text
                );
            }
        }
        // Compare against the parsed plain text, not the raw source: code
        // spans render without their backticks.
        let inlines = super::super::model::parse_markdown(&format!("{source}\n"))
            .into_iter()
            .flat_map(|block| match block {
                Block::Paragraph(inlines) => inlines,
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        let parsed = plain_text(&inlines);
        let reassembled: Vec<&str> = lines
            .iter()
            .flat_map(|line| line.text.split_whitespace())
            .collect();
        let expected: Vec<&str> = parsed.split_whitespace().collect();
        assert_eq!(reassembled, expected, "wrapped lines reassemble exactly");
    }

    #[test]
    fn table_cell_text_appears_exactly_once() {
        let pages = laid(
            "| alpha beta gamma delta epsilon zeta eta theta |\n|---|\n| one two three four five six seven eight nine ten |\n",
        );
        let text: String = pages[0]
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            text.matches("epsilon").count(),
            1,
            "header cell rendered once: {text:?}"
        );
        assert_eq!(
            text.matches("seven").count(),
            1,
            "body cell rendered once: {text:?}"
        );
    }

    #[test]
    fn large_blocks_flow_onto_the_heading_page_instead_of_stranding_the_heading() {
        let mut source = String::from("# Overview\n\nIntroductory sentence before the list.\n\n");
        for i in 1..=60 {
            source.push_str(&format!(
                "- Item {i}: detailed description that fills a full line of the list on the page.\n"
            ));
        }
        let pages = laid(&source);
        assert!(
            pages[0].lines.len() >= 20,
            "page 0 must hold the heading, intro, and the first chunk of the list, got {} lines",
            pages[0].lines.len()
        );
        assert!(
            pages.len() <= 2,
            "60 single-line list items plus heading should fit in 2 pages, got {}",
            pages.len()
        );
    }

    #[test]
    fn wrapped_list_items_stay_within_the_right_margin() {
        let source = "- A long bullet item with enough words and [a link](https://example.com) on the second line so it wraps across the page measure at least twice without overflowing the right margin.\n";
        let pages = laid(source);
        assert_eq!(pages.len(), 1);
        assert!(pages[0].lines.len() >= 2);
        let right_edge = MARGIN_X + CONTENT_WIDTH + 2.0;
        for line in &pages[0].lines {
            assert!(
                line.x + line.width <= right_edge,
                "wrapped list line overflowed right margin ({} + {} > {}): {:?}",
                line.x,
                line.width,
                right_edge,
                line.text
            );
        }
        assert_eq!(pages[0].links.len(), 1);
    }

    #[test]
    fn tables_size_columns_by_content_measure() {
        let mut source = String::from("| Key | Description |\n|---|---|\n");
        for i in 0..8 {
            source.push_str(&format!(
                "| k{i} | A much longer description column with many words so content-aware sizing gives it most of the table width on row {i}. |\n"
            ));
        }
        let pages = laid(&source);
        assert_eq!(pages.len(), 1);
        // The second column's left edge (`line.x`) should start well to the
        // left of the midpoint (`MARGIN_X + CONTENT_WIDTH * 0.5`).
        let midpoint = MARGIN_X + CONTENT_WIDTH * 0.5;
        let second_col_x = pages[0]
            .lines
            .iter()
            .filter(|line| line.x > MARGIN_X + 20.0)
            .map(|line| line.x)
            .fold(f64::INFINITY, f64::min);
        assert!(
            second_col_x < midpoint - 60.0,
            "narrow first column should leave extra width for second column (second_col_x={second_col_x}, midpoint={midpoint})"
        );
    }

    #[test]
    fn code_blocks_preserve_blank_lines() {
        let pages = laid("```rust\nfn first() {}\n\nfn second() {}\n```\n");
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].lines.len(),
            3,
            "blank line inside code block must be preserved"
        );
    }

    fn long_source() -> String {
        let mut source = String::from("# Long\n\n");
        for block in 0..90 {
            match block % 4 {
                0 => source.push_str(&format!("## Section {block}\n\n")),
                1 => source.push_str("```\ncode line one\ncode line two\ncode line three\n```\n\n"),
                2 => source.push_str("> a quotation long enough to wrap across a narrow measure, twice over\n\n"),
                _ => source.push_str(&format!(
                    "Paragraph {block}, with enough words in it to wrap across the column more than once at any width a window is likely to have.\n\n"
                )),
            }
        }
        source
    }

    fn reflowed(source: &str, width: f64) -> Vec<MdPage> {
        layout_document_flow(
            &mut MdFonts::new(),
            &parse_markdown(source),
            MdFlow::Reflow { width },
            &MdImages::new(),
        )
    }

    /// Reflowed strips are the window's width, follow one another with no
    /// room lost between them, and never cut through a line: every line
    /// lies wholly inside the strip that holds it.
    #[test]
    fn reflow_strips_are_seamless_and_never_cut_a_line() {
        let pages = reflowed(&long_source(), 700.0);
        assert!(pages.len() >= 2, "a long document makes several strips");
        let mut lines = 0;
        for page in &pages {
            assert_eq!(page.width, 700.0);
            assert!(page.height > 0.0);
            for line in &page.lines {
                // y-up: the line spans top - height .. top.
                assert!(
                    line.top <= page.height + 1e-6,
                    "{} > {}",
                    line.top,
                    page.height
                );
                assert!(
                    line.top - line.height >= -1e-6,
                    "line cut at the strip bottom"
                );
                assert!(line.x + line.width <= 700.0 - REFLOW_MARGIN_X + 2.0);
                lines += 1;
            }
        }
        // Nothing lost or doubled by the cutting: the strips hold exactly
        // the lines the unpaginated fragments hold.
        let images = MdImages::new();
        let frame = Frame::new(MdFlow::Reflow { width: 700.0 }, &images);
        let frags = layout_blocks_with(
            &mut MdFonts::new(),
            &parse_markdown(&long_source()),
            1,
            &frame,
        );
        assert_eq!(
            lines,
            frags.iter().map(|frag| frag.lines.len()).sum::<usize>()
        );
        // The column is contiguous: reading positions run on without a gap.
        for pair in pages.windows(2) {
            assert!((pair[0].end_position - pair[1].start_position).abs() < 1e-9);
        }
    }

    #[test]
    fn a_narrower_window_wraps_into_more_lines() {
        let wide: usize = reflowed(&long_source(), 1100.0)
            .iter()
            .map(|page| page.lines.len())
            .sum();
        let narrow: usize = reflowed(&long_source(), 420.0)
            .iter()
            .map(|page| page.lines.len())
            .sum();
        assert!(narrow > wide, "narrow {narrow} vs wide {wide}");
        // And the measure never goes below the minimum.
        let tiny = reflowed("Text.\n", 10.0);
        assert_eq!(tiny[0].width, REFLOW_MIN_WIDTH);
    }

    /// Reading positions are what keeps a reader's place across a relayout,
    /// so they must rise through the document whichever flow laid it out.
    #[test]
    fn reading_positions_rise_through_both_flows() {
        let blocks = parse_markdown(&long_source());
        for flow in [MdFlow::Pages, MdFlow::Reflow { width: 520.0 }] {
            let pages = layout_document_flow(&mut MdFonts::new(), &blocks, flow, &MdImages::new());
            assert!(pages[0].start_position.abs() < 1e-9, "{flow:?}");
            for page in &pages {
                assert!(page.end_position >= page.start_position, "{flow:?}");
            }
            for pair in pages.windows(2) {
                assert!(pair[1].start_position >= pair[0].start_position, "{flow:?}");
            }
            let last = pages.last().map_or(0.0, |page| page.end_position);
            assert!(
                (last - blocks.len() as f64).abs() < 1e-6,
                "{flow:?}: {last}"
            );
        }
    }

    fn checker(width: u32, height: u32) -> std::sync::Arc<MdImage> {
        std::sync::Arc::new(MdImage {
            width,
            height,
            pixels: vec![0xff00_00ff; (width * height) as usize].into(),
        })
    }

    #[test]
    fn a_decoded_image_gets_its_own_line_and_shrinks_to_the_measure() {
        let mut images = MdImages::new();
        images.insert("big.png".to_owned(), checker(3000, 1500));
        images.insert("small.png".to_owned(), checker(40, 20));
        let source = "Before ![big](big.png) after.\n\n[![small](small.png)](https://example.com/)\n\n![missing](gone.png)\n";
        let pages = layout_document_flow(
            &mut MdFonts::new(),
            &parse_markdown(source),
            MdFlow::Pages,
            &images,
        );
        let image_lines: Vec<&MdLine> = pages[0]
            .lines
            .iter()
            .filter(|line| line.image.is_some())
            .collect();
        assert_eq!(image_lines.len(), 2, "two decoded images, one missing");
        let big = image_lines[0];
        assert!((big.width - CONTENT_WIDTH).abs() < 1e-6, "{}", big.width);
        assert!(
            (big.height - CONTENT_WIDTH / 2.0).abs() < 1e-6,
            "aspect kept"
        );
        let small = image_lines[1];
        assert_eq!((small.width, small.height), (40.0, 20.0), "never enlarged");
        // The text either side still renders, the linked image is clickable,
        // and the missing image falls back to its alt text.
        let text: String = pages[0]
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect();
        assert!(text.contains("Before") && text.contains("after."), "{text}");
        assert!(text.contains("missing"), "{text}");
        assert!(pages[0].links.iter().any(
            |(_, link)| matches!(link, MdLink::External(url) if url == "https://example.com/")
        ));
    }

    #[test]
    fn a_tall_image_fits_on_a_letter_page() {
        let mut images = MdImages::new();
        images.insert("tall.png".to_owned(), checker(300, 5000));
        let pages = layout_document_flow(
            &mut MdFonts::new(),
            &parse_markdown("![tall](tall.png)\n"),
            MdFlow::Pages,
            &images,
        );
        let line = pages[0]
            .lines
            .iter()
            .find(|line| line.image.is_some())
            .expect("image line");
        assert!(line.height <= CONTENT_HEIGHT + 1e-6, "{}", line.height);
    }
}
