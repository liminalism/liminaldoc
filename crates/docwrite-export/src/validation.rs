//! Shared export validation: detect what each destination can and cannot represent.
//!
//! Rather than silently discarding manuscript features, [`validate_export`] and
//! [`validate_snapshot`] inspect a [`PublicationSnapshot`] against a target
//! [`ExportDestination`] and report structured issues before or alongside export.

use docwrite_model::{BlockId, BlockKind, Book, NoteKind};

use crate::snapshot::PublicationSnapshot;

/// Target format for publication export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportDestination {
    /// Styled Word document (`.docx`) for editorial and InDesign template handoff.
    Docx,
    /// InDesign Markup Language package (`.idml`) with master spreads and threaded frames.
    Idml,
    /// Multi-file LaTeX project (`.tex` + `liminaldoc.sty` + `references.bib`).
    Latex,
    /// Multi-file Typst project (`.typ` + `template.typ` + `references.bib`).
    Typst,
    /// Semantic Markdown (`.md`).
    Markdown,
    /// Plain text (`.txt`).
    PlainText,
    /// Direct typeset PDF (`.pdf`).
    Pdf,
}

impl ExportDestination {
    /// Human-readable label for the destination.
    pub fn name(self) -> &'static str {
        match self {
            Self::Docx => "DOCX",
            Self::Idml => "IDML",
            Self::Latex => "LaTeX",
            Self::Typst => "Typst",
            Self::Markdown => "Markdown",
            Self::PlainText => "Plain Text",
            Self::Pdf => "PDF",
        }
    }
}

/// Severity of a validation finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportSeverity {
    /// The feature is approximated or omitted in the target format without aborting export.
    Warning,
    /// The feature cannot be represented or a referenced target is broken.
    Error,
}

/// A single validation finding for a manuscript feature on a target destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportIssue {
    /// Severity of the issue.
    pub severity: ExportSeverity,
    /// Short machine-readable feature identifier (e.g. `"tables"`, `"endnotes"`, `"drop_caps"`).
    pub feature: String,
    /// Human-readable explanation of what happens in the destination format.
    pub message: String,
    /// Specific block where the issue was found, if applicable.
    pub block: Option<BlockId>,
}

/// Complete validation report for a [`PublicationSnapshot`] and [`ExportDestination`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportValidationReport {
    /// Issues detected for the target destination.
    pub issues: Vec<ExportIssue>,
}

impl ExportValidationReport {
    /// True when no errors or warnings were found.
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }

    /// True when any [`ExportSeverity::Error`] is present.
    pub fn has_errors(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity == ExportSeverity::Error)
    }

    /// Warnings in report order.
    pub fn warnings(&self) -> Vec<&ExportIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == ExportSeverity::Warning)
            .collect()
    }

    /// Errors in report order.
    pub fn errors(&self) -> Vec<&ExportIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == ExportSeverity::Error)
            .collect()
    }
}

/// Validate `book` for exporting to `destination`.
pub fn validate_export(book: &Book, destination: ExportDestination) -> ExportValidationReport {
    let snapshot = PublicationSnapshot::from_book(book);
    validate_snapshot(&snapshot, destination)
}

/// Validate an already-constructed [`PublicationSnapshot`] for exporting to `destination`.
pub fn validate_snapshot(
    snapshot: &PublicationSnapshot,
    destination: ExportDestination,
) -> ExportValidationReport {
    let mut issues = Vec::new();

    // 1. Check tables.
    let first_table_block = snapshot.blocks().find_map(|block| {
        matches!(block.kind, BlockKind::TableCell { .. }).then_some(block.id).flatten()
    });
    let has_tables = snapshot
        .blocks()
        .any(|block| matches!(block.kind, BlockKind::TableCell { .. }));
    if has_tables && matches!(destination, ExportDestination::PlainText) {
        issues.push(ExportIssue {
            severity: ExportSeverity::Error,
            feature: "tables".into(),
            message: "Plain text export cannot represent table structure.".into(),
            block: first_table_block,
        });
    }

    // 2. Check endnotes vs footnotes.
    let first_endnote = snapshot
        .notes
        .iter()
        .find(|note| note.kind == NoteKind::Endnote);
    if let Some(endnote) = first_endnote {
        match destination {
            ExportDestination::Idml | ExportDestination::Typst => {
                issues.push(ExportIssue {
                    severity: ExportSeverity::Warning,
                    feature: "endnotes".into(),
                    message: format!(
                        "{} exports endnotes using standard footnote elements.",
                        destination.name()
                    ),
                    block: endnote.block_id,
                });
            }
            ExportDestination::PlainText => {
                issues.push(ExportIssue {
                    severity: ExportSeverity::Warning,
                    feature: "endnotes".into(),
                    message: "Plain text export omits note bodies.".into(),
                    block: endnote.block_id,
                });
            }
            _ => {}
        }
    }

    // 3. Check footnotes in PlainText.
    if destination == ExportDestination::PlainText
        && let Some(footnote) = snapshot
            .notes
            .iter()
            .find(|note| note.kind == NoteKind::Footnote)
    {
        issues.push(ExportIssue {
            severity: ExportSeverity::Warning,
            feature: "footnotes".into(),
            message: "Plain text export omits footnote bodies.".into(),
            block: footnote.block_id,
        });
    }

    // 4. Check image blocks (missing asset paths or unsupported destination).
    for block in snapshot.blocks() {
        if let BlockKind::Image { asset } = &block.kind {
            let missing_asset = asset.as_ref().is_none_or(|path| path.trim().is_empty());
            if missing_asset {
                issues.push(ExportIssue {
                    severity: ExportSeverity::Warning,
                    feature: "image_asset".into(),
                    message: "Image block has no bundle asset path; a placeholder path will be emitted.".into(),
                    block: block.id,
                });
            }
            if destination == ExportDestination::PlainText {
                issues.push(ExportIssue {
                    severity: ExportSeverity::Warning,
                    feature: "images".into(),
                    message: "Plain text export keeps only the image caption/alt text.".into(),
                    block: block.id,
                });
            }
        }
    }

    // 5. Check citations and broken links.
    for block in snapshot.blocks() {
        for key in &block.citations {
            let known = snapshot.bibliography.iter().any(|b| &b.key == key)
                || snapshot.sources.iter().any(|s| &s.id == key);
            if !known {
                issues.push(ExportIssue {
                    severity: ExportSeverity::Error,
                    feature: "broken_citation".into(),
                    message: format!("Citation key '{key}' is not in the book's sources or bibliography."),
                    block: block.id,
                });
            }
        }
        for run in &block.runs {
            if let Some(link) = &run.marks.link
                && link.trim().is_empty()
            {
                issues.push(ExportIssue {
                    severity: ExportSeverity::Error,
                    feature: "broken_link".into(),
                    message: "Hyperlink run has an empty target URL.".into(),
                    block: block.id,
                });
            }
        }
    }

    // 6. Check drop caps and OpenType features in formats that do not carry them.
    let uses_drop_caps = snapshot.chapters.iter().any(|chapter| {
        snapshot
            .style(&chapter.template.first_paragraph_style)
            .drop_cap_lines
            >= 2
    }) || snapshot.styles.iter().any(|s| s.drop_cap_lines >= 2);
    if uses_drop_caps
        && matches!(
            destination,
            ExportDestination::Markdown | ExportDestination::PlainText
        )
    {
        issues.push(ExportIssue {
            severity: ExportSeverity::Warning,
            feature: "drop_caps".into(),
            message: format!(
                "{} does not represent drop-cap line counts.",
                destination.name()
            ),
            block: None,
        });
    }

    // 7. Check index terms in destinations that do not emit index entries.
    if !snapshot.index_terms.is_empty()
        && matches!(
            destination,
            ExportDestination::Markdown
                | ExportDestination::PlainText
                | ExportDestination::Docx
                | ExportDestination::Idml
        )
    {
        issues.push(ExportIssue {
            severity: ExportSeverity::Warning,
            feature: "index_terms".into(),
            message: format!(
                "{} export does not emit back-of-book index markers.",
                destination.name()
            ),
            block: Some(snapshot.index_terms[0].block),
        });
    }

    ExportValidationReport { issues }
}
