//! PDF, Markdown, DOCX, IDML, Typst and LaTeX export, plus publication
//! snapshots, export validation and preflight.

mod docx;
mod idml;
mod latex;
mod markdown;
mod pdf;
mod preflight;
mod snapshot;
mod typst;
mod validation;

pub use docx::{export_docx, export_docx_snapshot};
pub use idml::{IdmlInspection, export_idml, export_idml_snapshot, validate_idml_package};
pub use latex::{LatexProject, export_latex_project, export_latex_snapshot, latex_escape};
pub use markdown::{export_markdown, export_markdown_snapshot};
pub use pdf::{PdfExport, export_pdf, export_pdf_family};
pub use preflight::{AssetFacts, PreflightReport, preflight};
pub use snapshot::{
    PublicationSnapshot, PublishedBlock, PublishedChapter, PublishedItem, PublishedNote,
    PublishedPart, PublishedTable, PublishedTableCell, SemanticStyle, SourceAnchor,
    chapter_file_stem, sanitize_bib_key,
};
pub use typst::{TypstProject, export_typst_project, export_typst_snapshot};
pub use validation::{
    ExportDestination, ExportIssue, ExportSeverity, ExportValidationReport, validate_export,
    validate_snapshot,
};

use docwrite_model::{BlockKind, Book};

/// One exportable block, flattened from the book in reading order.
#[derive(Clone, Debug)]
pub struct ExportBlock {
    /// Paragraph kind: heading, quote, image, caption or paragraph.
    pub kind: String,
    /// The text.
    pub text: String,
    /// Some run is bold.
    pub bold: bool,
    /// Some run is italic.
    pub italic: bool,
    /// The first link target, if any.
    pub link: Option<String>,
    /// The note attached to the block, if any.
    pub note: Option<String>,
    /// The chapter it is in.
    pub chapter: String,
    /// Character runs over `text` (character ranges) with their marks.
    pub runs: Vec<docwrite_model::Run>,
}

/// Every block of the book, chapter titles included, in reading order.
pub fn blocks_of(book: &Book) -> Vec<ExportBlock> {
    let snapshot = PublicationSnapshot::from_book(book);
    snapshot
        .blocks()
        .map(|block| ExportBlock {
            kind: match block.kind {
                BlockKind::ChapterTitle | BlockKind::Subhead => "heading".into(),
                BlockKind::BlockQuote => "quote".into(),
                BlockKind::Image { .. } => "image".into(),
                BlockKind::Caption => "caption".into(),
                _ => "paragraph".into(),
            },
            text: block.text.clone(),
            bold: block.has_bold(),
            italic: block.has_italic(),
            link: block.first_link().map(str::to_owned),
            note: block.note.as_ref().map(|note| note.text.clone()),
            chapter: block.chapter_title.clone(),
            runs: block.runs.clone(),
        })
        .collect()
}
