//! Normalized, editor-free publication snapshot between [`Book`] and the exporters.
//!
//! [`PublicationSnapshot`] captures what is being published—parts, chapters,
//! semantic blocks, resolved style names, footnotes/endnotes, citations,
//! bibliography records, index terms, and asset paths—free of editor state
//! such as selection, caret, undo history, and page-layout caches.

use std::collections::{BTreeMap, BTreeSet};

use docwrite_model::{
    Align, BibliographyEntry, BlockId, BlockKind, Book, ChapterId, ChapterStart, ChapterTemplate,
    IndexTerm, NoteId, NoteKind, PageMaster, ParagraphStyle, PartId, Run, SourceNote,
};

/// Semantic role of a published paragraph, independent of physical appearance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticStyle {
    /// Chapter heading (`Chapter Title`).
    ChapterTitle,
    /// Opening body paragraph after a title, subhead, or scene break (`First Paragraph`).
    FirstParagraph,
    /// Standard body paragraph (`Body`).
    Body,
    /// Section subhead (`Subhead`).
    Subhead,
    /// Indented block quotation (`Block Quote`).
    BlockQuote,
    /// Chapter or section epigraph (`Epigraph`).
    Epigraph,
    /// Figure or plate image (`Image`).
    Image,
    /// Caption beneath an image or table (`Caption`).
    Caption,
    /// Lineated verse (`Verse`).
    Verse,
    /// Bibliography entry (`Bibliography`).
    BibliographyEntry,
    /// Ornamental or blank scene break (`Scene Break`).
    SceneBreak,
    /// Cell inside a structured table (`Table Cell`).
    TableCell,
}

impl SemanticStyle {
    /// Canonical style identifier (no spaces) used by InDesign, Word, LaTeX, and Typst.
    pub fn style_id(self) -> &'static str {
        match self {
            Self::ChapterTitle => "ChapterTitle",
            Self::FirstParagraph => "FirstParagraph",
            Self::Body => "Body",
            Self::Subhead => "Subhead",
            Self::BlockQuote => "BlockQuote",
            Self::Epigraph => "Epigraph",
            Self::Image => "Image",
            Self::Caption => "Caption",
            Self::Verse => "Verse",
            Self::BibliographyEntry => "Bibliography",
            Self::SceneBreak => "SceneBreak",
            Self::TableCell => "TableCell",
        }
    }

    /// Human-readable style name matching LiminalDoc's stylesheet conventions.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::ChapterTitle => "Chapter Title",
            Self::FirstParagraph => "First Paragraph",
            Self::Body => "Body",
            Self::Subhead => "Subhead",
            Self::BlockQuote => "Block Quote",
            Self::Epigraph => "Epigraph",
            Self::Image => "Image",
            Self::Caption => "Caption",
            Self::Verse => "Verse",
            Self::BibliographyEntry => "Bibliography",
            Self::SceneBreak => "Scene Break",
            Self::TableCell => "Table Cell",
        }
    }
}

/// A resolved footnote or endnote attached to a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedNote {
    /// Stable note identifier in the book model.
    pub id: NoteId,
    /// 1-based sequential note number in reading order.
    pub number: u32,
    /// Whether this note is a page footnote or an endnote.
    pub kind: NoteKind,
    /// Plain text body of the note.
    pub text: String,
    /// The block to which this note is anchored, if from a manuscript block.
    pub block_id: Option<BlockId>,
}

/// One normalized block in reading order within a [`PublishedChapter`].
#[derive(Clone, Debug, PartialEq)]
pub struct PublishedBlock {
    /// Stable block identifier (`None` only for a synthesized chapter opener title).
    pub id: Option<BlockId>,
    /// Chapter owning this block.
    pub chapter_id: ChapterId,
    /// Chapter title metadata.
    pub chapter_title: String,
    /// Underlying model block kind.
    pub kind: BlockKind,
    /// Normalized semantic role.
    pub semantic_style: SemanticStyle,
    /// Resolved paragraph style name from the book's stylesheet and chapter template.
    pub style_name: String,
    /// Direct alignment override on this block, if any.
    pub align: Option<Align>,
    /// Text content of the block.
    pub text: String,
    /// Character runs covering `text`.
    pub runs: Vec<Run>,
    /// Resolved footnote or endnote attached to this block, if any.
    pub note: Option<PublishedNote>,
    /// Citation keys referenced within this block.
    pub citations: Vec<String>,
    /// Index terms anchored to this block.
    pub index_entries: Vec<String>,
}

impl PublishedBlock {
    /// Whether any run in the block carries bold formatting.
    pub fn has_bold(&self) -> bool {
        self.runs.iter().any(|run| run.marks.bold)
    }

    /// Whether any run in the block carries italic formatting.
    pub fn has_italic(&self) -> bool {
        self.runs.iter().any(|run| run.marks.italic)
    }

    /// The first hyperlink target in the block's runs, if any.
    pub fn first_link(&self) -> Option<&str> {
        self.runs
            .iter()
            .find_map(|run| run.marks.link.as_deref())
    }
}

/// One cell in a reconstructed [`PublishedTable`].
#[derive(Clone, Debug, PartialEq)]
pub struct PublishedTableCell {
    /// Column index (0-based).
    pub column: usize,
    /// Horizontal column span (`>= 1`).
    pub col_span: usize,
    /// Vertical row span (`>= 1`).
    pub row_span: usize,
    /// Paragraphs inside this cell in reading order.
    pub paragraphs: Vec<PublishedBlock>,
}

/// A contiguous table reconstructed from [`BlockKind::TableCell`] blocks.
#[derive(Clone, Debug, PartialEq)]
pub struct PublishedTable {
    /// Stable table identifier within the book.
    pub table_id: u64,
    /// Total number of columns.
    pub columns: usize,
    /// Relative column widths in thousandths of a point.
    pub widths: Vec<u32>,
    /// Rows of cells in reading order.
    pub rows: Vec<Vec<PublishedTableCell>>,
}

/// A structural element inside a chapter: either a standalone block or a reconstructed table.
#[derive(Clone, Debug, PartialEq)]
pub enum PublishedItem {
    /// A normal paragraph, heading, quote, image, verse, or scene break.
    Block(PublishedBlock),
    /// A structured table grouping contiguous cell blocks.
    Table(PublishedTable),
}

/// A normalized chapter in reading order.
#[derive(Clone, Debug, PartialEq)]
pub struct PublishedChapter {
    /// 1-based chapter number in reading order.
    pub number: usize,
    /// Stable chapter identifier.
    pub id: ChapterId,
    /// Part owning this chapter.
    pub part_id: PartId,
    /// Title of the owning part.
    pub part_title: String,
    /// 0-based index of the owning part.
    pub part_index: usize,
    /// True when this chapter is the first chapter in its part.
    pub starts_part: bool,
    /// Chapter title metadata.
    pub title: String,
    /// Deterministic, filesystem-safe stem such as `"001-opening"` or `"001-chapter-1"`.
    pub file_stem: String,
    /// Resolved chapter template.
    pub template: ChapterTemplate,
    /// Resolved page master for this chapter.
    pub master: PageMaster,
    /// Opener label (e.g. `"Chapter 1"`) when the chapter is titled.
    pub opener_label: Option<String>,
    /// Whether the template emits a generated chapter title block at the start.
    pub emits_generated_title: bool,
    /// Blocks in reading order (including any synthesized chapter opener title).
    pub blocks: Vec<PublishedBlock>,
}

impl PublishedChapter {
    /// Return the chapter's content with contiguous `TableCell` blocks grouped into [`PublishedTable`]s.
    pub fn items(&self) -> Vec<PublishedItem> {
        group_items(&self.blocks)
    }
}

/// Summary of a part in the book.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedPart {
    /// Stable part identifier.
    pub id: PartId,
    /// Part title.
    pub title: String,
    /// Chapter IDs belonging to this part.
    pub chapters: Vec<ChapterId>,
}

/// Where a manuscript [`BlockId`] was emitted in a generated multi-file project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAnchor {
    /// Project-relative file path, such as `"chapters/001-opening.tex"`.
    pub file: String,
    /// 1-based line number in `file`.
    pub line: usize,
    /// Stable anchor label emitted at that location, such as `"block-1"`.
    pub anchor: String,
}

/// Normalized, editor-free snapshot of a [`Book`] ready for publication export.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicationSnapshot {
    /// Manuscript title.
    pub title: String,
    /// Whether the book requests a generated table of contents.
    pub has_contents: bool,
    /// Paragraph styles defined on the book.
    pub styles: Vec<ParagraphStyle>,
    /// Page masters defined on the book.
    pub masters: Vec<PageMaster>,
    /// Chapter templates defined on the book.
    pub templates: Vec<ChapterTemplate>,
    /// Primary page master governing trim size and default margins.
    pub primary_master: PageMaster,
    /// Parts in reading order.
    pub parts: Vec<PublishedPart>,
    /// Chapters in reading order.
    pub chapters: Vec<PublishedChapter>,
    /// All footnotes and endnotes in reading order.
    pub notes: Vec<PublishedNote>,
    /// Normalized bibliography entries (including cited sources converted to entries).
    pub bibliography: Vec<BibliographyEntry>,
    /// Captured research source notes.
    pub sources: Vec<SourceNote>,
    /// Non-citation index terms.
    pub index_terms: Vec<IndexTerm>,
    /// Deduplicated bundle-relative asset paths referenced by image blocks.
    pub assets: Vec<String>,
}

impl PublicationSnapshot {
    /// Build a normalized publication snapshot from `book`.
    pub fn from_book(book: &Book) -> Self {
        let styles = book.paragraph_styles().to_vec();
        let masters = book.page_masters().to_vec();
        let templates = book.chapter_templates().to_vec();
        let default_template = templates
            .iter()
            .find(|t| t.name == "Chapter")
            .or_else(|| templates.first())
            .cloned()
            .unwrap_or_else(default_chapter_template);
        let primary_master = masters
            .iter()
            .find(|m| m.name == default_template.master)
            .or_else(|| masters.first())
            .cloned()
            .unwrap_or_else(default_page_master);

        let mut index_by_block: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut cite_by_block: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut index_terms = Vec::new();
        for term in book.index_terms() {
            if let Some(cite_key) = term.term.strip_prefix("cite:") {
                if !cite_key.is_empty() {
                    cite_by_block
                        .entry(term.block.raw())
                        .or_default()
                        .push(cite_key.to_string());
                }
            } else {
                index_by_block
                    .entry(term.block.raw())
                    .or_default()
                    .push(term.term.clone());
                index_terms.push(term.clone());
            }
        }

        let mut parts = Vec::new();
        let mut chapters = Vec::new();
        let mut notes = Vec::new();
        let mut assets_set = BTreeSet::new();
        let mut all_cited_keys = BTreeSet::new();
        let mut note_number = 1u32;
        let mut chapter_number = 0usize;
        let mut titled_chapter_number = 0u32;

        for (part_index, part) in book.parts().iter().enumerate() {
            let mut part_chapters = Vec::new();
            for (chap_idx_in_part, chapter) in part.chapters().iter().enumerate() {
                chapter_number += 1;
                part_chapters.push(chapter.id());

                let template = templates
                    .iter()
                    .find(|t| t.name == chapter.template())
                    .cloned()
                    .unwrap_or_else(|| default_template.clone());
                let master = masters
                    .iter()
                    .find(|m| m.name == template.master)
                    .cloned()
                    .unwrap_or_else(|| primary_master.clone());

                let opener_label = if !chapter.title().is_empty() {
                    titled_chapter_number += 1;
                    let prefix = if template.opener.is_empty() {
                        "Chapter"
                    } else {
                        template.opener.as_str()
                    };
                    Some(format!("{prefix} {titled_chapter_number}"))
                } else {
                    None
                };

                let starts_with_title_block = chapter
                    .sections()
                    .iter()
                    .flat_map(|s| s.blocks())
                    .next()
                    .is_some_and(|b| matches!(b.kind(), BlockKind::ChapterTitle));
                let emits_generated_title =
                    template.show_title && !starts_with_title_block && !chapter.title().is_empty();

                let mut blocks = Vec::new();
                if emits_generated_title {
                    blocks.push(PublishedBlock {
                        id: None,
                        chapter_id: chapter.id(),
                        chapter_title: chapter.title().to_string(),
                        kind: BlockKind::ChapterTitle,
                        semantic_style: SemanticStyle::ChapterTitle,
                        style_name: if template.title_style.is_empty() {
                            SemanticStyle::ChapterTitle.display_name().into()
                        } else {
                            template.title_style.clone()
                        },
                        align: None,
                        text: chapter.title().to_string(),
                        runs: Vec::new(),
                        note: None,
                        citations: Vec::new(),
                        index_entries: Vec::new(),
                    });
                }

                // Track whether the next Body paragraph is the first body paragraph
                // of the chapter or follows a heading / scene break.
                let mut expect_first_paragraph = true;

                for section in chapter.sections() {
                    for block in section.blocks() {
                        if let BlockKind::Image {
                            asset: Some(asset),
                        } = block.kind()
                            && !asset.trim().is_empty()
                        {
                            assets_set.insert(asset.clone());
                        }

                        let (semantic_style, style_name) =
                            resolve_style(block.kind(), expect_first_paragraph, &template);

                        expect_first_paragraph = matches!(
                            block.kind(),
                            BlockKind::ChapterTitle | BlockKind::Subhead | BlockKind::SceneBreak
                        );

                        let resolved_note = block.note().and_then(|note_id| {
                            book.note(note_id).ok().map(|note| {
                                let published = PublishedNote {
                                    id: note.id(),
                                    number: note_number,
                                    kind: note.kind(),
                                    text: note.text(),
                                    block_id: Some(block.id()),
                                };
                                note_number += 1;
                                notes.push(published.clone());
                                published
                            })
                        });

                        let mut citations: Vec<String> = block
                            .runs()
                            .iter()
                            .filter_map(|run| run.marks.citation.clone())
                            .collect();
                        if let Some(extra) = cite_by_block.get(&block.id().raw()) {
                            for key in extra {
                                if !citations.contains(key) {
                                    citations.push(key.clone());
                                }
                            }
                        }
                        for key in &citations {
                            all_cited_keys.insert(key.clone());
                        }

                        let index_entries = index_by_block
                            .get(&block.id().raw())
                            .cloned()
                            .unwrap_or_default();

                        blocks.push(PublishedBlock {
                            id: Some(block.id()),
                            chapter_id: chapter.id(),
                            chapter_title: chapter.title().to_string(),
                            kind: block.kind().clone(),
                            semantic_style,
                            style_name,
                            align: block.align(),
                            text: block.text(),
                            runs: block.runs().to_vec(),
                            note: resolved_note,
                            citations,
                            index_entries,
                        });
                    }
                }

                let file_stem = chapter_file_stem(chapter_number, chapter.id(), chapter.title());
                chapters.push(PublishedChapter {
                    number: chapter_number,
                    id: chapter.id(),
                    part_id: part.id(),
                    part_title: part.title().to_string(),
                    part_index,
                    starts_part: chap_idx_in_part == 0 && !part.title().is_empty(),
                    title: chapter.title().to_string(),
                    file_stem,
                    template,
                    master,
                    opener_label,
                    emits_generated_title,
                    blocks,
                });
            }
            parts.push(PublishedPart {
                id: part.id(),
                title: part.title().to_string(),
                chapters: part_chapters,
            });
        }

        // Normalize bibliography: start with book.bibliography(), and add any
        // cited SourceNotes whose id is not already a bibliography key.
        let mut bibliography = book.bibliography().to_vec();
        for source in book.sources() {
            if !bibliography.iter().any(|entry| entry.key == source.id)
                && (all_cited_keys.contains(&source.id) || !source.citation.is_empty())
            {
                bibliography.push(BibliographyEntry {
                    key: source.id.clone(),
                    kind: "misc".into(),
                    title: if source.citation.is_empty() {
                        source.document.clone()
                    } else {
                        source.citation.clone()
                    },
                    author: String::new(),
                    issued: String::new(),
                });
            }
        }

        Self {
            title: book.title().to_string(),
            has_contents: book.has_contents(),
            styles,
            masters,
            templates,
            primary_master,
            parts,
            chapters,
            notes,
            bibliography,
            sources: book.sources().to_vec(),
            index_terms,
            assets: assets_set.into_iter().collect(),
        }
    }

    /// Iterate over every block across all chapters in reading order.
    pub fn blocks(&self) -> impl Iterator<Item = &PublishedBlock> {
        self.chapters.iter().flat_map(|chapter| chapter.blocks.iter())
    }

    /// Look up a paragraph style by name, falling back to `ParagraphStyle::default()`.
    pub fn style(&self, name: &str) -> ParagraphStyle {
        self.styles
            .iter()
            .find(|s| s.name == name)
            .cloned()
            .unwrap_or_else(|| ParagraphStyle {
                name: name.to_string(),
                ..ParagraphStyle::default()
            })
    }

    /// Render the normalized bibliography as BibTeX.
    pub fn to_bibtex(&self) -> String {
        let mut out = String::new();
        for entry in &self.bibliography {
            let kind = if entry.kind.trim().is_empty() {
                "book"
            } else {
                entry.kind.trim()
            };
            let key = sanitize_bib_key(&entry.key);
            out.push_str(&format!("@{kind}{{{key},\n"));
            if !entry.title.is_empty() {
                out.push_str(&format!("  title = {{{}}},\n", entry.title));
            }
            if !entry.author.is_empty() {
                out.push_str(&format!("  author = {{{}}},\n", entry.author));
            }
            if !entry.issued.is_empty() {
                out.push_str(&format!("  year = {{{}}},\n", entry.issued));
            }
            out.push_str("}\n\n");
        }
        out
    }
}

fn resolve_style(
    kind: &BlockKind,
    is_first_body: bool,
    template: &ChapterTemplate,
) -> (SemanticStyle, String) {
    match kind {
        BlockKind::ChapterTitle => (
            SemanticStyle::ChapterTitle,
            if template.title_style.is_empty() {
                SemanticStyle::ChapterTitle.display_name().into()
            } else {
                template.title_style.clone()
            },
        ),
        BlockKind::Body if is_first_body && !template.first_paragraph_style.is_empty() => (
            SemanticStyle::FirstParagraph,
            template.first_paragraph_style.clone(),
        ),
        BlockKind::Body => (
            SemanticStyle::Body,
            if template.body_style.is_empty() {
                SemanticStyle::Body.display_name().into()
            } else {
                template.body_style.clone()
            },
        ),
        BlockKind::Subhead => (
            SemanticStyle::Subhead,
            SemanticStyle::Subhead.display_name().into(),
        ),
        BlockKind::BlockQuote => (
            SemanticStyle::BlockQuote,
            SemanticStyle::BlockQuote.display_name().into(),
        ),
        BlockKind::Epigraph => (
            SemanticStyle::Epigraph,
            SemanticStyle::Epigraph.display_name().into(),
        ),
        BlockKind::Image { .. } => (
            SemanticStyle::Image,
            SemanticStyle::Image.display_name().into(),
        ),
        BlockKind::Caption => (
            SemanticStyle::Caption,
            SemanticStyle::Caption.display_name().into(),
        ),
        BlockKind::Verse => (
            SemanticStyle::Verse,
            SemanticStyle::Verse.display_name().into(),
        ),
        BlockKind::BibliographyEntry => (
            SemanticStyle::BibliographyEntry,
            SemanticStyle::BibliographyEntry.display_name().into(),
        ),
        BlockKind::SceneBreak => (
            SemanticStyle::SceneBreak,
            SemanticStyle::SceneBreak.display_name().into(),
        ),
        BlockKind::TableCell { .. } => (
            SemanticStyle::TableCell,
            SemanticStyle::TableCell.display_name().into(),
        ),
    }
}

/// Build a deterministic, human-friendly filename stem from chapter number, ID, and title.
pub fn chapter_file_stem(number: usize, id: ChapterId, title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let cleaned: String = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if cleaned.is_empty() {
        format!("{number:03}-chapter-c{}", id.raw())
    } else {
        let truncated: String = cleaned.chars().take(40).collect();
        let trimmed = truncated.trim_end_matches('-');
        format!("{number:03}-{trimmed}")
    }
}

/// Sanitize a citation key for BibTeX / LaTeX / Typst.
pub fn sanitize_bib_key(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "ref".into()
    } else {
        cleaned
    }
}

fn group_items(blocks: &[PublishedBlock]) -> Vec<PublishedItem> {
    let mut items = Vec::new();
    let mut idx = 0;
    while idx < blocks.len() {
        if let BlockKind::TableCell {
            table,
            columns,
            widths,
            ..
        } = &blocks[idx].kind
        {
            let table_id = *table;
            let mut max_cols = (*columns).max(1);
            let mut table_widths = widths.clone();
            let mut row_map: BTreeMap<usize, BTreeMap<usize, PublishedTableCell>> = BTreeMap::new();
            while idx < blocks.len() {
                let BlockKind::TableCell {
                    table: t,
                    row,
                    column,
                    columns: cols,
                    span,
                    row_span,
                    widths: w,
                } = &blocks[idx].kind
                else {
                    break;
                };
                if *t != table_id {
                    break;
                }
                max_cols = max_cols.max(*cols).max(*column + 1);
                if table_widths.is_empty() && !w.is_empty() {
                    table_widths = w.clone();
                }
                let cell = row_map
                    .entry(*row)
                    .or_default()
                    .entry(*column)
                    .or_insert_with(|| PublishedTableCell {
                        column: *column,
                        col_span: (*span).max(1),
                        row_span: (*row_span).max(1),
                        paragraphs: Vec::new(),
                    });
                cell.paragraphs.push(blocks[idx].clone());
                idx += 1;
            }
            let rows = row_map
                .into_values()
                .map(|cols| cols.into_values().collect())
                .collect();
            items.push(PublishedItem::Table(PublishedTable {
                table_id,
                columns: max_cols,
                widths: table_widths,
                rows,
            }));
        } else {
            items.push(PublishedItem::Block(blocks[idx].clone()));
            idx += 1;
        }
    }
    items
}

fn default_page_master() -> PageMaster {
    PageMaster {
        name: "Right Body".into(),
        width_pt: 432.0,
        height_pt: 648.0,
        margin_top: 54.0,
        margin_bottom: 54.0,
        margin_inner: 54.0,
        margin_outer: 36.0,
        folio: true,
        running_head: true,
        facing: true,
    }
}

fn default_chapter_template() -> ChapterTemplate {
    ChapterTemplate {
        name: "Chapter".into(),
        master: "Right Body".into(),
        opener: "Chapter".into(),
        title_style: "Chapter Title".into(),
        body_style: "Body".into(),
        first_paragraph_style: "First Paragraph".into(),
        start: ChapterStart::NextRecto,
        show_opener_folio: false,
        show_title: false,
    }
}
