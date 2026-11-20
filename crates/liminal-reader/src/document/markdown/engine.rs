//! A [`DocumentEngine`] for Markdown documents.
//!
//! `MarkdownEngine::open_flow` parses, decodes the local images and lays out
//! the whole document up front. The parsed blocks and decoded images are
//! kept, so a relayout for a new window width or the other flow only shapes
//! and paginates again.
//!
//! Layout is up front because
//! Markdown has no per-page object tree to compile lazily, so `compile_page`
//! only builds the search/selection substrate and the document-space raster
//! payload for one laid page. Raster workers re-shape each visible line at
//! device scale through the same cosmic-text path as the chrome renderer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cosmic_text::{Attrs, Buffer, Color, Family, Metrics, Shaping, Style, SwashCache, Weight};

use crate::document::engine::{
    CancellationFlag, CompiledArtifact, CompiledArtifacts, DocumentCompileWorker,
    DocumentDescriptor, DocumentEngine, DocumentEngineError, DocumentFlow, DocumentRasterWorker,
    PageGeometry, RasterPass, SemanticArtifact, TextArtifact,
};
use crate::document::features::{
    DocumentLink, LinkTarget, OutlineNode, OutlineSource, PageStructure,
};
use crate::document::tile::{TileDemand, TileKey, TileSurface, TileTier, ZoomBucket};
use crate::document::{DocumentId, PageIndex};
use crate::geometry::{Affine, PointF, RectF};
use crate::paint::PixelSurface;
use crate::text::{
    CharacterGeometry, TextSubstrate, cluster_lines, transform_characters_to_document,
};

use super::layout::{
    MdFlow, MdImage, MdImages, MdInk, MdLine, MdLink, MdPage, MdSpan, layout_document_flow,
};
use super::model::{Block, parse_markdown};
#[cfg(test)]
use super::theme::PAGE_WIDTH;
use super::theme::{MdPalette, palette_for};

/// First Markdown document id. PDF ids count up from 100 and synthetic and
/// empty engines use small constants; starting here keeps every engine's ids
/// disjoint for the life of the process.
static NEXT_MARKDOWN_ID: AtomicU64 = AtomicU64::new(1_000_000_000);

/// One laid page in document space: the raster payload `compile_page` builds.
#[derive(Debug, Clone)]
pub struct MarkdownPage {
    /// Document-space lines; spans keep layout byte offsets into `text`.
    pub lines: Vec<MarkdownLine>,
    /// Document-space background fills.
    pub fills: Vec<(RectF, MdInk)>,
    operation_count: usize,
}

/// One laid line in document space.
#[derive(Debug, Clone)]
pub struct MarkdownLine {
    pub x: f64,
    pub baseline: f64,
    pub top: f64,
    pub height: f64,
    pub width: f64,
    pub size: f32,
    pub text: String,
    pub spans: Vec<MdSpan>,
    /// An image line draws this over `x, top, width, height`.
    pub image: Option<Arc<MdImage>>,
}

impl MarkdownPage {
    /// Count lines, spans, and fills for cache accounting.
    pub fn operation_count(&self) -> usize {
        self.operation_count
    }

    /// Rough retained bytes for the memory arbiter.
    pub fn estimated_bytes(&self) -> u64 {
        self.lines
            .iter()
            .map(|line| line.text.len() as u64 + line.spans.len() as u64 * 96 + 128)
            .sum::<u64>()
            + self.fills.len() as u64 * 64
    }
}

/// A Markdown document opened for reading.
#[derive(Debug, Clone)]
pub struct MarkdownEngine {
    descriptor: DocumentDescriptor,
    pages: Arc<Vec<MdPage>>,
    source: PathBuf,
    /// The parsed document and its decoded images, kept for relayout.
    blocks: Arc<Vec<Block>>,
    images: Arc<MdImages>,
    flow: MdFlow,
}

impl MarkdownEngine {
    /// Parse and lay out a Markdown file as Letter pages.
    pub fn open(path: &Path) -> Result<Self, DocumentEngineError> {
        Self::open_flow(path, MdFlow::Pages)
    }

    /// Parse a Markdown file, decode its local images, and lay it out in
    /// `flow`.
    pub fn open_flow(path: &Path, flow: MdFlow) -> Result<Self, DocumentEngineError> {
        let bytes = std::fs::read(path).map_err(|error| {
            DocumentEngineError::Engine(format!("could not read {}: {error}", path.display()))
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let blocks = parse_markdown(text);
        let images = super::images::load_images(&blocks, path.parent());
        let display_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Markdown document")
            .to_owned();
        Ok(Self::laid_out(
            display_name,
            path.to_path_buf(),
            Arc::new(blocks),
            Arc::new(images),
            flow,
        ))
    }

    /// Parse and lay out Markdown source without a file, for tests and tools.
    pub fn open_source(source_name: &str, text: &str) -> Self {
        Self::open_source_flow(source_name, text, MdFlow::Pages)
    }

    /// [`MarkdownEngine::open_source`] in a given flow. Relative image paths
    /// resolve against the current directory.
    pub fn open_source_flow(source_name: &str, text: &str, flow: MdFlow) -> Self {
        let blocks = parse_markdown(text);
        let images = super::images::load_images(&blocks, None);
        Self::laid_out(
            source_name.to_owned(),
            PathBuf::from(source_name),
            Arc::new(blocks),
            Arc::new(images),
            flow,
        )
    }

    /// The same document in another flow, reusing the parse and the images.
    pub fn with_flow(&self, flow: MdFlow) -> Self {
        Self::laid_out(
            self.descriptor.display_name.clone(),
            self.source.clone(),
            Arc::clone(&self.blocks),
            Arc::clone(&self.images),
            flow,
        )
    }

    /// The flow this engine was laid out in.
    pub fn md_flow(&self) -> MdFlow {
        self.flow
    }

    /// The laid pages, for tests and tools.
    pub fn pages(&self) -> &[MdPage] {
        &self.pages
    }

    fn laid_out(
        display_name: String,
        source: PathBuf,
        blocks: Arc<Vec<Block>>,
        images: Arc<MdImages>,
        flow: MdFlow,
    ) -> Self {
        let pages =
            layout_document_flow(&mut super::layout::MdFonts::new(), &blocks, flow, &images);
        let geometries: Vec<PageGeometry> = pages
            .iter()
            .map(|page| PageGeometry {
                crop: RectF {
                    x: 0.0,
                    y: 0.0,
                    width: page.width,
                    height: page.height,
                },
                rotation: 0,
            })
            .collect();
        let mut anchors = HashMap::new();
        let mut slug_counts: HashMap<String, usize> = HashMap::new();
        let mut outline = Vec::new();
        for (index, page) in pages.iter().enumerate() {
            let page_index = PageIndex(index as u32);
            for heading in &page.headings {
                let count = slug_counts.entry(heading.slug.clone()).or_insert(0);
                if *count == 0 {
                    anchors.insert(heading.slug.clone(), (page_index, heading.rect));
                } else {
                    anchors
                        .entry(format!("{}-{}", heading.slug, *count))
                        .or_insert((page_index, heading.rect));
                }
                *count += 1;
                outline.push(OutlineNode {
                    title: Arc::from(heading.title.as_str()),
                    page: page_index,
                    target_region: Some(heading.rect),
                    depth: u16::from(heading.level.saturating_sub(1)),
                    source: OutlineSource::Synthesized,
                });
            }
        }
        let mut page_links: Vec<Arc<[DocumentLink]>> = Vec::new();
        for page in &pages {
            let mut links = Vec::new();
            for (rect, target) in &page.links {
                let target = match target {
                    MdLink::External(url) => Some(LinkTarget::External(Arc::from(url.as_str()))),
                    MdLink::Anchor(slug) => {
                        resolve_anchor(&anchors, slug).map(|(page, region)| LinkTarget::Internal {
                            page,
                            target_region: Some(region),
                        })
                    }
                };
                if let Some(target) = target {
                    links.push(DocumentLink {
                        source_region: *rect,
                        target,
                    });
                }
            }
            page_links.push(links.into());
        }
        Self {
            descriptor: DocumentDescriptor {
                id: DocumentId(NEXT_MARKDOWN_ID.fetch_add(1, Ordering::Relaxed)),
                display_name,
                page_count: pages.len() as u32,
                page_geometries: geometries.into(),
                outline: outline.into(),
                page_links: page_links.into(),
            },
            pages: Arc::new(pages),
            source,
            blocks,
            images,
            flow,
        }
    }
}

/// Resolve a `#anchor` against heading slugs, trying the raw anchor first and
/// then its GitHub slug form (authors write both `#Hello World` and
/// `#hello-world`).
fn resolve_anchor(
    anchors: &HashMap<String, (PageIndex, RectF)>,
    slug: &str,
) -> Option<(PageIndex, RectF)> {
    anchors
        .get(slug)
        .or_else(|| anchors.get(&slug.to_lowercase()))
        .or_else(|| anchors.get(&super::model::slug(slug)))
        .copied()
}

#[derive(Debug)]
struct MarkdownCompileWorker {
    engine: MarkdownEngine,
}

impl DocumentCompileWorker for MarkdownCompileWorker {
    fn compile_page(
        &mut self,
        page: PageIndex,
        page_to_doc: Affine,
        cancellation: &CancellationFlag,
    ) -> Result<Arc<CompiledArtifacts>, DocumentEngineError> {
        compile_markdown_page(&self.engine, page, page_to_doc, cancellation)
    }
}

struct MarkdownRasterWorker {
    engine: MarkdownEngine,
    fonts: RasterFonts,
}

impl std::fmt::Debug for MarkdownRasterWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MarkdownRasterWorker")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

/// Per-worker shaping context over the shared font database (one scan per
/// process, see `text::fonts`), with the worker's own glyph caches.
struct RasterFonts {
    font_system: cosmic_text::FontSystem,
    swash: SwashCache,
    families: crate::text::fonts::EmbeddedFamilies,
}

impl RasterFonts {
    fn new() -> Self {
        let (font_system, families) = crate::text::fonts::font_system();
        Self {
            font_system,
            swash: SwashCache::new(),
            families,
        }
    }
}

impl DocumentRasterWorker for MarkdownRasterWorker {
    fn raster_tile(
        &mut self,
        artifacts: &CompiledArtifacts,
        bucket: ZoomBucket,
        demand: TileDemand,
        pass: RasterPass,
        generation: u64,
        cancellation: &CancellationFlag,
    ) -> Result<TileSurface, DocumentEngineError> {
        raster_markdown_tile(
            &self.engine,
            &mut self.fonts,
            artifacts,
            bucket,
            demand,
            pass,
            generation,
            cancellation,
        )
    }
}

impl DocumentEngine for MarkdownEngine {
    fn descriptor(&self) -> &DocumentDescriptor {
        &self.descriptor
    }

    fn create_compile_worker(&self) -> Box<dyn DocumentCompileWorker> {
        Box::new(MarkdownCompileWorker {
            engine: self.clone(),
        })
    }

    fn create_raster_worker(&self) -> Box<dyn DocumentRasterWorker> {
        Box::new(MarkdownRasterWorker {
            engine: self.clone(),
            fonts: RasterFonts::new(),
        })
    }

    fn source_path(&self) -> Option<&Path> {
        Some(&self.source)
    }

    fn flow(&self) -> DocumentFlow {
        match self.flow {
            MdFlow::Pages => DocumentFlow::Paged,
            MdFlow::Reflow { .. } => DocumentFlow::Reflow {
                width: self.flow.page_width(),
            },
        }
    }

    fn can_reflow(&self) -> bool {
        true
    }

    fn relayout(&self, flow: DocumentFlow) -> Option<Arc<dyn DocumentEngine>> {
        let flow = match flow {
            DocumentFlow::Paged => MdFlow::Pages,
            DocumentFlow::Reflow { width } => MdFlow::Reflow { width },
        };
        Some(Arc::new(self.with_flow(flow)))
    }

    fn reading_position(&self, page: PageIndex, fraction: f64) -> Option<f64> {
        let laid = self.pages.get(page.0 as usize)?;
        let fraction = fraction.clamp(0.0, 1.0);
        Some(laid.start_position + (laid.end_position - laid.start_position) * fraction)
    }

    fn locate_reading_position(&self, position: f64) -> Option<(PageIndex, f64)> {
        if self.pages.is_empty() {
            return None;
        }
        // The last page starting at or before the position, interpolated
        // within. Pages are in reading order, so starts never decrease.
        let index = self
            .pages
            .partition_point(|page| page.start_position <= position)
            .saturating_sub(1);
        let page = &self.pages[index];
        let span = page.end_position - page.start_position;
        let fraction = if span > f64::EPSILON {
            ((position - page.start_position) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some((PageIndex(index as u32), fraction))
    }
}

fn compile_markdown_page(
    engine: &MarkdownEngine,
    page: PageIndex,
    page_to_doc: Affine,
    cancellation: &CancellationFlag,
) -> Result<Arc<CompiledArtifacts>, DocumentEngineError> {
    if cancellation.is_cancelled() {
        return Err(DocumentEngineError::Cancelled);
    }
    let geometry = *engine
        .descriptor
        .page_geometries
        .get(page.0 as usize)
        .ok_or(DocumentEngineError::PageOutOfRange(page))?;
    let laid = engine
        .pages
        .get(page.0 as usize)
        .ok_or(DocumentEngineError::PageOutOfRange(page))?;

    let mut characters = Vec::new();
    let mut utf16 = Vec::new();
    for (line_index, line) in laid.lines.iter().enumerate() {
        push_line_characters(line, line_index as u32, &mut characters, &mut utf16);
        utf16.push('\n' as u16);
    }
    let lines = Arc::new(cluster_lines(page, &characters, page_to_doc));
    transform_characters_to_document(&mut characters, page_to_doc);
    let substrate = Arc::new(TextSubstrate {
        utf16: utf16.into(),
        characters: characters.into(),
        lines,
    });

    let mut raster_lines = Vec::with_capacity(laid.lines.len());
    let mut operation_count = 0usize;
    for line in &laid.lines {
        // Document space is y-down by viewer contract: the placement flips
        // the y-up top edge above the baseline, so no reordering is needed.
        let origin = page_to_doc.apply(PointF {
            x: line.x,
            y: line.baseline,
        });
        let top = page_to_doc.apply(PointF {
            x: line.x,
            y: line.top,
        });
        operation_count += 1 + line.spans.len();
        raster_lines.push(MarkdownLine {
            x: origin.x,
            baseline: origin.y,
            top: top.y,
            height: line.height,
            width: line.width,
            size: line.size,
            text: line.text.clone(),
            spans: line.spans.clone(),
            image: line.image.clone(),
        });
    }
    let mut fills = Vec::with_capacity(laid.fills.len());
    for (rect, ink) in &laid.fills {
        fills.push((page_to_doc.apply_rect(*rect), *ink));
        operation_count += 1;
    }
    let markdown = Arc::new(MarkdownPage {
        lines: raster_lines,
        fills,
        operation_count,
    });
    let mut structure = PageStructure::page_box(geometry.display_box());
    if let Some(links) = engine.descriptor.page_links.get(page.0 as usize) {
        structure.links = Arc::clone(links);
    }
    Ok(Arc::new(CompiledArtifacts {
        page,
        geometry,
        semantic: SemanticArtifact::Markdown(Arc::clone(&markdown)),
        compiled: CompiledArtifact::Markdown(markdown),
        text: TextArtifact::Synthetic(substrate),
        structure,
        lowering_degraded: false,
    }))
}

/// Build one laid line's substrate characters from its shaped glyphs. Chars
/// without glyphs (spaces) advance a pen by the line's mean advance so
/// selection stays aligned with the rendered text.
fn push_line_characters(
    line: &MdLine,
    object_id: u32,
    characters: &mut Vec<CharacterGeometry>,
    utf16: &mut Vec<u16>,
) {
    let char_count = line.text.chars().count().max(1) as f64;
    let fallback_advance = (line.width / char_count).max(1.0);
    let mut pen = line.x;
    for (byte, ch) in line.text.char_indices() {
        let covering = line
            .glyphs
            .iter()
            .find(|glyph| glyph.start <= byte && byte < glyph.end)
            .map(|glyph| (line.x + f64::from(glyph.x), f64::from(glyph.w).max(0.5)));
        let (x, width) = covering.unwrap_or_else(|| {
            let x = pen;
            pen += fallback_advance;
            (x, fallback_advance)
        });
        if covering.is_some() {
            pen = (x + width).max(pen);
        }
        let bold = line
            .spans
            .iter()
            .any(|span| span.bold && span.start <= byte && byte < span.end);
        let index = utf16.len();
        let mut encoded = [0; 2];
        let utf16_len = ch.encode_utf16(&mut encoded).len();
        utf16.extend_from_slice(&encoded[..utf16_len]);
        characters.push(CharacterGeometry {
            unicode: Some(ch),
            origin: PointF {
                x,
                y: line.baseline,
            },
            bounds: RectF {
                x,
                y: line.top - line.height,
                width,
                height: line.height,
            },
            nominal_height: line.height,
            font_size: f64::from(line.size),
            bold,
            object_id,
            char_index: index,
            utf16_len,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn raster_markdown_tile(
    engine: &MarkdownEngine,
    fonts: &mut RasterFonts,
    artifacts: &CompiledArtifacts,
    bucket: ZoomBucket,
    demand: TileDemand,
    pass: RasterPass,
    generation: u64,
    cancellation: &CancellationFlag,
) -> Result<TileSurface, DocumentEngineError> {
    if cancellation.is_cancelled() {
        return Err(DocumentEngineError::Cancelled);
    }
    let CompiledArtifact::Markdown(page) = &artifacts.compiled else {
        return Err(DocumentEngineError::Engine(
            "markdown raster worker received a non-markdown page".to_owned(),
        ));
    };
    let palette = palette_for(demand.color_mode);
    let width = demand.page_device_rect.width;
    let height = demand.page_device_rect.height;
    let stride = width as usize;
    let mut pixels = vec![MdInk::Paper.resolve(&palette); stride.saturating_mul(height as usize)];
    let scale = bucket.scale();
    let rect = demand.page_document_rect;

    for (fill, ink) in &page.fills {
        let x0 = ((fill.x - rect.x) * scale).floor() as i32;
        let y0 = ((fill.y - rect.y) * scale).floor() as i32;
        let x1 = ((fill.x + fill.width - rect.x) * scale).ceil() as i32;
        let y1 = ((fill.y + fill.height - rect.y) * scale).ceil() as i32;
        fill_rect_i32(
            &mut pixels,
            stride,
            width,
            height,
            x0,
            y0,
            x1,
            y1,
            ink.resolve(&palette),
        );
    }

    for line in &page.lines {
        let line_top = (line.top - rect.y) * scale;
        let line_bottom = (line.top + line.height - rect.y) * scale;
        if line_bottom < 0.0 || line_top > f64::from(height) {
            continue;
        }
        if cancellation.is_cancelled() {
            return Err(DocumentEngineError::Cancelled);
        }
        if let Some(image) = &line.image {
            draw_image(
                &mut pixels,
                stride,
                width,
                height,
                image,
                line,
                &rect,
                scale,
            );
            continue;
        }
        draw_markdown_line(
            fonts,
            &mut pixels,
            stride,
            width,
            height,
            &palette,
            line,
            &rect,
            scale,
        );
    }

    let tier = match pass {
        RasterPass::Thumbnail => TileTier::Thumbnail,
        RasterPass::Draft => TileTier::Draft,
        RasterPass::TextFirst => TileTier::TextFirst,
        RasterPass::Final => TileTier::Final,
    };
    Ok(TileSurface {
        key: TileKey {
            document: engine.descriptor.id,
            page: demand.page,
            bucket,
            coord: demand.coord,
            tier,
            variant: demand.variant,
        },
        generation,
        page_device_rect: demand.page_device_rect,
        page_document_rect: demand.page_document_rect,
        pixels: PixelSurface {
            width,
            height,
            stride,
            pixels: pixels.into(),
        },
        degraded: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn draw_markdown_line(
    fonts: &mut RasterFonts,
    pixels: &mut [u32],
    stride: usize,
    width: u32,
    height: u32,
    palette: &MdPalette,
    line: &MarkdownLine,
    tile_rect: &RectF,
    scale: f64,
) {
    if line.text.is_empty() {
        return;
    }
    let size_px = (f64::from(line.size) * scale).max(1.0) as f32;
    let metrics = Metrics::new(size_px, size_px * super::theme::LINE_HEIGHT_FACTOR);
    let mut buffer = Buffer::new(&mut fonts.font_system, metrics);
    let spans: Vec<(&str, Attrs<'_>)> = line
        .spans
        .iter()
        .filter_map(|span| {
            let text = line.text.get(span.start..span.end)?;
            if text.is_empty() {
                return None;
            }
            let family = fonts.families.select(span.mono, span.bold, span.italic);
            let attrs = Attrs::new()
                .family(match family {
                    Some(name) => Family::Name(name),
                    None if span.mono => Family::Monospace,
                    None => Family::SansSerif,
                })
                .weight(if span.bold {
                    Weight::BOLD
                } else {
                    Weight::NORMAL
                })
                .style(if span.italic {
                    Style::Italic
                } else {
                    Style::Normal
                })
                .color(span_color(span.color.resolve(palette)));
            Some((text, attrs))
        })
        .collect();
    if spans.is_empty() {
        return;
    }
    // Unbounded width: the line was already wrapped at layout, so shaping
    // must never re-wrap it here.
    let runs = {
        let mut borrowed = buffer.borrow_with(&mut fonts.font_system);
        borrowed.set_size(None, None);
        borrowed.set_rich_text(spans, &Attrs::new(), Shaping::Advanced, None);
        borrowed.shape_until_scroll(true);
        borrowed
            .layout_runs()
            .map(|run| {
                (
                    run.line_top,
                    run.line_y,
                    run.line_height,
                    run.glyphs
                        .iter()
                        .map(|glyph| (glyph.start, glyph.end, glyph.x, glyph.w))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    let base_x = ((line.x - tile_rect.x) * scale) as f32;
    let base_y = ((line.top - tile_rect.y) * scale) as f32;
    let line_height_px = (line.height * scale) as f32;
    let v_inset = (line_height_px * 0.08).round() as i32;
    for (run_top, run_baseline, _run_height, glyphs) in &runs {
        let origin_x = base_x.round() as i32;
        let origin_y = (base_y + run_top).round() as i32;
        let baseline_y = (base_y + run_baseline).round() as i32;
        // Inline backgrounds first, then strike/underline resolved against
        // the device-scale glyphs, then the glyphs themselves.
        for span in &line.spans {
            let Some((x0, x1)) = span_device_range(glyphs, span) else {
                continue;
            };
            if let Some(bg) = span.bg {
                fill_rect_i32(
                    pixels,
                    stride,
                    width,
                    height,
                    origin_x + x0.round() as i32,
                    origin_y + v_inset,
                    origin_x + x1.round() as i32,
                    origin_y + line_height_px.round() as i32 - v_inset,
                    bg.resolve(palette),
                );
            }
            let color = span.color.resolve(palette);
            let thickness = scale.max(1.0).round() as i32;
            if span.strike {
                let y = baseline_y - (size_px * 0.28).round() as i32;
                fill_rect_i32(
                    pixels,
                    stride,
                    width,
                    height,
                    origin_x + x0.round() as i32,
                    y,
                    origin_x + x1.round() as i32,
                    y + thickness,
                    color,
                );
            }
            if span.underline {
                let y = baseline_y + (size_px * 0.12).max(1.0).round() as i32;
                fill_rect_i32(
                    pixels,
                    stride,
                    width,
                    height,
                    origin_x + x0.round() as i32,
                    y,
                    origin_x + x1.round() as i32,
                    y + thickness,
                    color,
                );
            }
        }
    }
    buffer.draw(
        &mut fonts.font_system,
        &mut fonts.swash,
        Color::rgb(0, 0, 0),
        |x, y, glyph_width, glyph_height, glyph_color| {
            // Per-span colors were set in `Attrs`; the draw color only tints
            // spans that kept the default. Blend every pixel the same way.
            let argb = glyph_color.0;
            for row in 0..glyph_height as i32 {
                let target_y = base_y.round() as i32 + y + row;
                if target_y < 0 || target_y >= height as i32 {
                    continue;
                }
                for column in 0..glyph_width as i32 {
                    let target_x = base_x.round() as i32 + x + column;
                    if target_x < 0 || target_x >= width as i32 {
                        continue;
                    }
                    let index = target_y as usize * stride + target_x as usize;
                    pixels[index] = blend_xrgb(pixels[index], argb);
                }
            }
        },
    );
}

/// Draw an image line scaled into its box: sampled bilinearly from the
/// decoded pixels and blended over the paper by its alpha.
#[allow(clippy::too_many_arguments)]
fn draw_image(
    pixels: &mut [u32],
    stride: usize,
    width: u32,
    height: u32,
    image: &MdImage,
    line: &MarkdownLine,
    tile_rect: &RectF,
    scale: f64,
) {
    let left = (line.x - tile_rect.x) * scale;
    let top = (line.top - tile_rect.y) * scale;
    let box_width = line.width * scale;
    let box_height = line.height * scale;
    if box_width < 0.5 || box_height < 0.5 || image.width == 0 || image.height == 0 {
        return;
    }
    let x0 = left.floor().max(0.0) as i64;
    let y0 = top.floor().max(0.0) as i64;
    let x1 = ((left + box_width).ceil() as i64).min(i64::from(width));
    let y1 = ((top + box_height).ceil() as i64).min(i64::from(height));
    let source_width = f64::from(image.width);
    let source_height = f64::from(image.height);
    let sample = |x: i64, y: i64| -> u32 {
        let x = x.clamp(0, i64::from(image.width) - 1) as usize;
        let y = y.clamp(0, i64::from(image.height) - 1) as usize;
        image.pixels[y * image.width as usize + x]
    };
    for target_y in y0..y1 {
        // Pixel centres map into source space; the edges clamp.
        let v = ((target_y as f64 + 0.5 - top) / box_height * source_height - 0.5)
            .clamp(0.0, source_height - 1.0);
        let row = v.floor() as i64;
        let fy = v - row as f64;
        for target_x in x0..x1 {
            let u = ((target_x as f64 + 0.5 - left) / box_width * source_width - 0.5)
                .clamp(0.0, source_width - 1.0);
            let column = u.floor() as i64;
            let fx = u - column as f64;
            let corners = [
                (sample(column, row), (1.0 - fx) * (1.0 - fy)),
                (sample(column + 1, row), fx * (1.0 - fy)),
                (sample(column, row + 1), (1.0 - fx) * fy),
                (sample(column + 1, row + 1), fx * fy),
            ];
            // Colour is weighted by alpha, so a transparent texel's
            // meaningless colour never bleeds into an edge.
            let mut alpha = 0.0;
            let mut channels = [0.0f64; 3];
            for (argb, weight) in corners {
                let a = f64::from((argb >> 24) & 0xff) / 255.0 * weight;
                alpha += a;
                channels[0] += f64::from((argb >> 16) & 0xff) * a;
                channels[1] += f64::from((argb >> 8) & 0xff) * a;
                channels[2] += f64::from(argb & 0xff) * a;
            }
            if alpha <= 0.0 {
                continue;
            }
            let pack = |value: f64| (value / alpha).round().clamp(0.0, 255.0) as u32;
            let argb = (((alpha * 255.0).round().clamp(0.0, 255.0) as u32) << 24)
                | (pack(channels[0]) << 16)
                | (pack(channels[1]) << 8)
                | pack(channels[2]);
            let index = target_y as usize * stride + target_x as usize;
            pixels[index] = blend_xrgb(pixels[index], argb);
        }
    }
}

/// Device-space x-range of a span from device-scale glyphs.
fn span_device_range(glyphs: &[(usize, usize, f32, f32)], span: &MdSpan) -> Option<(f32, f32)> {
    let mut x0 = f32::MAX;
    let mut x1 = f32::MIN;
    for (start, end, x, w) in glyphs {
        if *end > span.start && *start < span.end {
            x0 = x0.min(*x);
            x1 = x1.max(*x + *w);
        }
    }
    (x0 <= x1).then_some((x0, x1))
}

fn span_color(xrgb: u32) -> Color {
    Color::rgb(
        ((xrgb >> 16) & 0xff) as u8,
        ((xrgb >> 8) & 0xff) as u8,
        (xrgb & 0xff) as u8,
    )
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_i32(
    pixels: &mut [u32],
    stride: usize,
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: u32,
) {
    let left = x0.max(0).min(width as i32) as usize;
    let top = y0.max(0).min(height as i32) as usize;
    let right = x1.max(0).min(width as i32) as usize;
    let bottom = y1.max(0).min(height as i32) as usize;
    for row in top..bottom {
        pixels[row * stride + left..row * stride + right].fill(color);
    }
}

fn blend_xrgb(destination: u32, source_argb: u32) -> u32 {
    let alpha = (source_argb >> 24) & 0xff;
    let inverse = 255 - alpha;
    let channel = |shift: u32| {
        let source = (source_argb >> shift) & 0xff;
        let destination = (destination >> shift) & 0xff;
        (source * alpha + destination * inverse + 127) / 255
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::geometry::RectI;
    use crate::text::SearchIndex;

    const SAMPLE: &str = "# Shopping\n\nBuy *milk* and `eggs`.\n\n- [ ] milk\n- [x] eggs\n\n[store](https://example.com/)\n";

    #[test]
    fn open_source_builds_pages_outline_and_links() {
        let engine = MarkdownEngine::open_source("sample.md", SAMPLE);
        assert!(engine.descriptor().page_count >= 1);
        assert_eq!(engine.descriptor().outline.len(), 1);
        assert_eq!(engine.descriptor().outline[0].title.as_ref(), "Shopping");
        let links: usize = engine
            .descriptor()
            .page_links
            .iter()
            .map(|page| page.len())
            .sum();
        assert_eq!(links, 1);
    }

    #[test]
    fn anchors_resolve_to_heading_pages() {
        let engine = MarkdownEngine::open_source(
            "anchors.md",
            "# Top\n\nSee [below](#details).\n\n## Details\n",
        );
        let internal = engine
            .descriptor()
            .page_links
            .iter()
            .flat_map(|page| page.iter())
            .find(|link| matches!(&link.target, LinkTarget::Internal { .. }));
        assert!(
            internal.is_some(),
            "the #details link must resolve internally"
        );
    }

    /// Compile through a production placement: document space is y-down by
    /// viewer contract, and only a flipping transform exercises the real path.
    fn compile_first_page(
        engine: &MarkdownEngine,
    ) -> (Arc<CompiledArtifacts>, crate::document::PageLayoutIndex) {
        let layout = crate::document::PageLayoutIndex::build(
            &engine.descriptor().page_geometries,
            &crate::theme::Theme::default().metrics,
        );
        let placement = layout
            .placement(PageIndex(0))
            .expect("first page placement")
            .clone();
        let artifacts = engine
            .compile_page(
                PageIndex(0),
                placement.page_to_doc,
                &CancellationFlag::default(),
            )
            .expect("compile markdown page");
        (artifacts, layout)
    }

    #[test]
    fn compiled_substrate_is_searchable() {
        let engine = MarkdownEngine::open_source("sample.md", SAMPLE);
        let (artifacts, _) = compile_first_page(&engine);
        assert!(!artifacts.text.substrate().characters.is_empty());
        assert!(artifacts.compiled.operation_count() > 0);
        let mut index = SearchIndex::default();
        index.insert(PageIndex(0), Arc::clone(artifacts.text.substrate()));
        let hits = index.search_exact("milk", 8);
        assert_eq!(hits.len(), 2);
    }

    /// The copy path (`SelectionModel` over the search index) is
    /// engine-agnostic, but Markdown is where a silent clipboard first read
    /// as "copy is broken": pin the substrate-to-text leg so a future
    /// substrate regression cannot hide behind the clipboard again.
    #[test]
    fn markdown_selection_copies_through_the_search_index() {
        use crate::text::{SelectionModel, TextPosition};
        let engine = MarkdownEngine::open_source("sample.md", SAMPLE);
        let (artifacts, _) = compile_first_page(&engine);
        let substrate = Arc::clone(artifacts.text.substrate());
        let mut index = SearchIndex::default();
        index.insert(PageIndex(0), Arc::clone(&substrate));
        // Imitate `copy_document_selection`: page text out of the index,
        // sliced by the selection's UTF-16 offsets.
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(
            PageIndex(0),
            index.page_text(PageIndex(0)).expect("indexed page text"),
        );
        let mut selection = SelectionModel::default();
        selection.begin(TextPosition {
            page: PageIndex(0),
            utf16_index: 0,
        });
        selection.extend(TextPosition {
            page: PageIndex(0),
            utf16_index: substrate.utf16.len(),
        });
        let copied = selection.selected_text(&pages);
        assert!(copied.contains("Shopping"), "lost heading: {copied:?}");
        assert!(copied.contains("milk"), "lost body: {copied:?}");
        assert!(
            copied.len() >= substrate.utf16.len() / 2,
            "suspiciously short copy: {copied:?}"
        );
    }

    #[test]
    fn raster_tile_paints_text_over_paper() {
        let engine = MarkdownEngine::open_source("sample.md", SAMPLE);
        let (artifacts, layout) = compile_first_page(&engine);
        let placement = layout
            .placement(PageIndex(0))
            .expect("first page placement");
        let demand = TileDemand {
            page: PageIndex(0),
            coord: crate::document::tile::TileCoord { x: 0, y: 0 },
            page_device_rect: RectI {
                x: 0,
                y: 0,
                width: 256,
                height: 256,
            },
            page_document_rect: RectF {
                x: placement.bounds.x,
                y: placement.bounds.y,
                width: 256.0,
                height: 256.0,
            },
            distance_from_viewport: 0.0,
            visible: true,
            page_view_box: placement.view_box,
            color_mode: crate::document::ColorMode::Original,
            variant: 0,
        };
        let tile = engine
            .raster_tile(
                &artifacts,
                ZoomBucket::ONE,
                demand,
                RasterPass::Final,
                1,
                &CancellationFlag::default(),
            )
            .expect("raster markdown tile");
        let paper = MdInk::Paper.resolve(&palette_for(crate::document::ColorMode::Original));
        assert!(
            tile.pixels.pixels.iter().any(|pixel| *pixel != paper),
            "the tile must contain ink"
        );
    }

    #[test]
    fn wrapped_text_stays_inside_the_content_edge() {
        let engine = MarkdownEngine::open_source(
            "wrap.md",
            "Note: kitty already copied (`~/.config/kitty/` populated, matches old). No files copied by this survey.\n",
        );
        let (artifacts, layout) = compile_first_page(&engine);
        let placement = layout
            .placement(PageIndex(0))
            .expect("first page placement");
        let demand = TileDemand {
            page: PageIndex(0),
            coord: crate::document::tile::TileCoord { x: 0, y: 0 },
            page_device_rect: RectI {
                x: 0,
                y: 0,
                width: PAGE_WIDTH as u32,
                height: 256,
            },
            page_document_rect: RectF {
                x: placement.bounds.x,
                y: placement.bounds.y,
                width: PAGE_WIDTH,
                height: 256.0,
            },
            distance_from_viewport: 0.0,
            visible: true,
            page_view_box: placement.view_box,
            color_mode: crate::document::ColorMode::Original,
            variant: 0,
        };
        let tile = engine
            .raster_tile(
                &artifacts,
                ZoomBucket::ONE,
                demand,
                RasterPass::Final,
                1,
                &CancellationFlag::default(),
            )
            .expect("raster markdown tile");
        let paper = MdInk::Paper.resolve(&palette_for(crate::document::ColorMode::Original));
        // Content ends at the left margin plus the content width; past a few
        // pixels of antialiasing slack only paper may remain.
        let edge = (PAGE_WIDTH - crate::document::markdown::theme::MARGIN_X) as usize + 4;
        let mut ink = 0usize;
        for (index, pixel) in tile.pixels.pixels.iter().enumerate() {
            if index % tile.pixels.stride >= edge && *pixel != paper {
                ink += 1;
            }
        }
        assert_eq!(ink, 0, "wrapped text must not spill past the margins");
    }

    #[test]
    fn compiled_page_structure_carries_links_and_resolves_duplicate_heading_slugs() {
        let engine = MarkdownEngine::open_source(
            "dups.md",
            "# Top\n\nSee [first](#notes) and [second](#notes-1).\n\n## Notes\n\nFirst.\n\n## Notes\n\nSecond.\n",
        );
        let (artifacts, _) = compile_first_page(&engine);
        assert_eq!(
            artifacts.structure.links.len(),
            2,
            "compiled page structure must expose links for hit testing"
        );
        // GitHub numbers repeated slugs: `#notes` is the first heading,
        // `#notes-1` the second, so the two links land on different regions.
        let regions: Vec<RectF> = artifacts
            .structure
            .links
            .iter()
            .filter_map(|link| match &link.target {
                LinkTarget::Internal {
                    target_region: Some(region),
                    ..
                } => Some(*region),
                _ => None,
            })
            .collect();
        assert_eq!(regions.len(), 2, "both anchors must resolve internally");
        assert_ne!(
            regions[0], regions[1],
            "a duplicate heading must get its own -1 anchor"
        );
    }

    fn long_markdown() -> String {
        let mut source = String::new();
        for index in 0..150 {
            source.push_str(&format!(
                "## Part {index}\n\nParagraph {index} has words enough to wrap across a column, and then some more words after that.\n\n"
            ));
        }
        source
    }

    /// A place in the document maps to the same place after a relayout into
    /// the other flow and back, to within the block it sits in.
    #[test]
    fn reading_positions_survive_relayout() {
        let paged = MarkdownEngine::open_source("long.md", &long_markdown());
        assert!(!paged.flow().is_reflow());
        assert!(paged.can_reflow());
        let page = PageIndex(paged.descriptor().page_count / 2);
        let position = paged
            .reading_position(page, 0.5)
            .expect("markdown has reading positions");

        let reflowed = paged
            .relayout(DocumentFlow::Reflow { width: 640.0 })
            .expect("markdown relays out");
        assert_eq!(reflowed.flow(), DocumentFlow::Reflow { width: 640.0 });
        let (strip, fraction) = reflowed
            .locate_reading_position(position)
            .expect("position located");
        let back = reflowed
            .reading_position(strip, fraction)
            .expect("strip position");
        assert!((back - position).abs() < 1e-6, "{back} vs {position}");
        // Strip geometry is what the viewer places: the flow's width, and
        // heights that sum to the column with no Letter-page remnants.
        let geometries = &reflowed.descriptor().page_geometries;
        assert!(
            geometries
                .iter()
                .all(|geometry| geometry.crop.width == 640.0)
        );
        assert!(
            geometries
                .iter()
                .any(|geometry| geometry.crop.height != 1056.0)
        );
        // Same outline either way.
        assert_eq!(
            reflowed.descriptor().outline.len(),
            paged.descriptor().outline.len()
        );
    }

    #[test]
    fn a_relaid_document_is_a_new_document() {
        let first = MarkdownEngine::open_source("a.md", "# A\n");
        let second = first.with_flow(MdFlow::Reflow { width: 500.0 });
        // Caches are keyed by document id; a relayout must never reuse one.
        assert_ne!(first.descriptor().id, second.descriptor().id);
    }

    #[test]
    fn images_rasterize_into_their_box() {
        let directory = tempfile::tempdir().expect("temp dir");
        let picture = directory.path().join("red.png");
        image::RgbaImage::from_pixel(64, 32, image::Rgba([255, 0, 0, 255]))
            .save(&picture)
            .expect("write png");
        let document = directory.path().join("pic.md");
        std::fs::write(&document, "![red](red.png)\n").expect("write markdown");
        let engine = MarkdownEngine::open_flow(&document, MdFlow::Pages).expect("open");
        let (artifacts, layout) = compile_first_page(&engine);
        let placement = layout
            .placement(PageIndex(0))
            .expect("first page placement");
        let demand = TileDemand {
            page: PageIndex(0),
            coord: crate::document::tile::TileCoord { x: 0, y: 0 },
            page_device_rect: RectI {
                x: 0,
                y: 0,
                width: 256,
                height: 256,
            },
            page_document_rect: RectF {
                x: placement.bounds.x,
                y: placement.bounds.y,
                width: 256.0,
                height: 256.0,
            },
            distance_from_viewport: 0.0,
            visible: true,
            page_view_box: placement.view_box,
            color_mode: crate::document::ColorMode::Original,
            variant: 0,
        };
        let tile = engine
            .raster_tile(
                &artifacts,
                ZoomBucket::ONE,
                demand,
                RasterPass::Final,
                1,
                &CancellationFlag::default(),
            )
            .expect("raster");
        let red = tile
            .pixels
            .pixels
            .iter()
            .filter(|pixel| **pixel & 0x00ff_ffff == 0x00ff_0000)
            .count();
        // 64 x 32 at 96 dpi and zoom 1: about 2048 solid red pixels.
        assert!((1900..=2200).contains(&red), "{red} red pixels");
    }
}
