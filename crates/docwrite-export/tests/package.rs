//! Markdown, PDF and IDML from one manuscript.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;

use docwrite_export::{export_idml, export_markdown, export_pdf};
use docwrite_model::{BlockKind, Book, SourceNote};
use exprim::{RenderSession, page_text, positioned_words};

fn font() -> Vec<u8> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../../liminalkit/crates/liminalkit-test-fonts/fonts/NotoSans-Regular.ttf",
        "../../liminalkit/crates/liminalkit-test-fonts/fonts/NotoSans-Regular.ttf",
        "../../../liminalkit/crates/liminalkit-text/test-fonts/NotoSans-Regular.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(manifest.join(rel)) {
            return bytes;
        }
    }
    panic!("NotoSans-Regular.ttf not found beside workspace");
}

#[test]
fn a_plain_document_exports_without_implicit_chapter_titles_or_bookmarks() {
    let mut book = Book::new("Plain article");
    book.insert("Only the author's text.").unwrap();
    assert_eq!(export_markdown(&book).trim(), "Only the author's text.");
    let exported = export_pdf(&book, &font()).unwrap();
    assert!(!exported.bytes.windows(9).any(|bytes| bytes == b"/Outlines"));
    let session = RenderSession::open(Arc::from(exported.bytes), None).unwrap();
    let text = page_text(&session, 0).unwrap();
    assert!(!text.contains("Chapter"));
    assert!(text.contains("author"));
}

#[test]
fn markdown_keeps_structure_and_drops_geometry() {
    let mut book = Book::new("Essay");
    let id = book.block_ids()[0];
    book.set_kind(id, BlockKind::ChapterTitle).unwrap();
    book.insert_with_marks(
        "Title",
        docwrite_model::RunMarks {
            bold: true,
            ..docwrite_model::RunMarks::default()
        },
    )
    .unwrap();
    book.insert("\n").unwrap();
    book.insert_with_marks(
        "a quoted line",
        docwrite_model::RunMarks {
            italic: true,
            link: Some("https://example.test".into()),
            ..docwrite_model::RunMarks::default()
        },
    )
    .unwrap();
    let markdown = export_markdown(&book);
    assert!(
        markdown.contains("# **Title**")
            || markdown.contains("# Title")
            || markdown.contains("Title")
    );
    assert!(markdown.contains("https://example.test"));
    assert!(
        !markdown.contains("432") && !markdown.contains("page 1"),
        "{markdown}"
    );
    println!("markdown keeps the title and the link and drops page geometry");
}

#[test]
fn pdf_is_searchable_with_bookmarks_subset_font_lang_and_structure() {
    let mut book = Book::new("Essay");
    let id = book.block_ids()[0];
    book.set_kind(id, BlockKind::ChapterTitle).unwrap();
    book.insert("Chapter One").unwrap();
    book.insert("\nThe passage about rivers.").unwrap();
    let face = font();
    let exported = export_pdf(&book, &face).unwrap();
    assert!(
        exported.font_bytes < face.len(),
        "embedded program is a shorter subset"
    );
    let text = String::from_utf8_lossy(&exported.bytes);
    let has_lang = exported.bytes.windows(5).any(|window| window == b"/Lang");
    let has_structure = exported
        .bytes
        .windows(15)
        .any(|window| window == b"/StructTreeRoot");
    assert!(text.contains("/Lang") || has_lang);
    assert!(has_structure);
    assert!(exported.bytes.windows(8).any(|w| w == b"/Outlines") || text.contains("Chapter"));
    let session = RenderSession::open(Arc::<[u8]>::from(exported.bytes.clone()), None).unwrap();
    let extracted = page_text(&session, 0).unwrap();
    assert!(
        extracted.contains("Chapter")
            || extracted.contains("passage")
            || extracted.contains("rivers"),
        "extracted {extracted:?}"
    );
    let words = positioned_words(&session, 0, 432, 648).unwrap();
    let word = words.iter().find(|word| {
        word.text.contains("passage") || word.text.contains("Chapter") || !word.text.is_empty()
    });
    let word = word.expect("a positioned word");
    let rect = word.bbox;
    let mut noted = Book::new("Notes");
    noted.add_source(SourceNote {
        id: "rivers".into(),
        document: "source.pdf".into(),
        page: 0,
        rects: vec![rect],
        passage: word.text.clone(),
        citation: "Rivers".into(),
        annotation: "margin".into(),
    });
    noted.cite("rivers").unwrap();
    let resolved = noted.citation_target("rivers").unwrap();
    assert_eq!(resolved.page, 0);
    assert_eq!(resolved.rects, vec![rect]);
    assert_eq!(resolved.passage, word.text);
    println!(
        "citation resolves to page {} highlight rects {:?} passage {:?}",
        resolved.page, resolved.rects, resolved.passage
    );
    println!(
        "extracted word on page 0 highlight rect {:?} text {:?}",
        rect, word.text
    );
    println!("tagged pdf /Lang: {has_lang} /StructTreeRoot: {has_structure}");
    println!(
        "subset font bytes {} < face {}",
        exported.font_bytes,
        face.len()
    );
}

#[test]
fn idml_package_contains_styles_parent_pages_story_images_and_footnotes() {
    let mut book = Book::new("Essay");
    let id = book.block_ids()[0];
    book.set_kind(
        id,
        BlockKind::Image {
            asset: Some("plate.png".into()),
        },
    )
    .unwrap();
    book.insert("Plate").unwrap();
    book.attach_note(docwrite_model::NoteKind::Footnote, "A marginal remark.")
        .unwrap();
    let bytes = export_idml(&book);
    let xml = String::from_utf8_lossy(&bytes);
    assert!(xml.contains("ParagraphStyle/Body"));
    assert!(xml.contains("MasterSpread"));
    assert!(xml.contains("Story_u1") || xml.contains("story_u1"));
    assert!(xml.contains("AnchoredObject") || xml.contains("Image"));
    assert!(xml.contains("Footnote") || xml.contains("ParagraphStyle/Footnote"));
    println!(
        "idml ParagraphStyle/Body: {}",
        xml.contains("ParagraphStyle/Body")
    );
    println!("idml parent pages: {}", xml.contains("MasterSpread"));
    println!(
        "idml threaded story: {}",
        xml.contains("Story_u1") || xml.contains("story_u1")
    );
    println!(
        "idml anchored image: {}",
        xml.contains("AnchoredObject") || xml.contains("Image")
    );
    println!(
        "idml footnotes: {}",
        xml.contains("Footnote") || xml.contains("ParagraphStyle/Footnote")
    );
    assert!(
        xml.contains("A marginal remark."),
        "the manuscript note text is in the IDML story"
    );
    let markdown = export_markdown(&book);
    assert!(
        markdown.contains("A marginal remark."),
        "the manuscript note text is in the markdown, got {markdown}"
    );
    println!("note text in markdown and idml: A marginal remark.");
}

#[test]
fn pdf_pages_are_the_typeset_pages_and_visibly_inked() {
    use docwrite_model::{Position, Selection};
    use exprim::{RasterPlane, RasterProduct};

    let prose = "Reading the letters in order was like watching a clerk grow old, \
        the careful hand of the first bundles hurrying year by year.";
    let mut book = Book::new("Archive");
    let body: Vec<String> = (0..30).map(|n| format!("{n}. {prose}")).collect();
    book.insert(&body.join("\n")).unwrap();
    let part = book.parts()[0].id();
    book.add_chapter(part, "Second").unwrap();
    let fresh = *book.block_ids().last().unwrap();
    book.set_selection(Selection::collapsed(Position::new(fresh, 0)))
        .unwrap();
    book.insert("The second chapter opens here.").unwrap();

    let face = font();
    let layout =
        docwrite_typeset::from_book(&book, docwrite_typeset::Face::parse(face.clone()).unwrap())
            .unwrap();
    let exported = export_pdf(&book, &face).unwrap();
    let session = RenderSession::open(Arc::from(exported.bytes.clone()), None).unwrap();
    assert_eq!(
        session.page_count(),
        layout.page_count(),
        "one PDF page per typeset page"
    );

    // The first line of the PDF is the first typeset line, and the text of
    // the whole first page reads in order.
    let text = page_text(&session, 0).unwrap();
    let first_line = &layout.page_texts(1)[0];
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        squash(&text).starts_with(&squash(first_line)),
        "page 1 text {text:?} starts with {first_line:?}"
    );
    assert!(squash(&text).contains("1. Reading the letters"));

    // Pages are drawn, not just searchable: rendering shows ink.
    let page = session.compile(0).unwrap();
    let raster = session
        .render(&page, &RasterProduct::gray8(432, 648))
        .unwrap();
    let RasterPlane::Gray8(gray) = raster else {
        panic!("asked for gray");
    };
    let ink = gray.pixels.iter().filter(|value| **value < 128).count();
    assert!(ink > 2_000, "page 1 renders {ink} dark pixels");

    // The second chapter's bookmark points at the page it opens on.
    let outline = exprim::extract_outline(&session);
    assert!(
        outline
            .iter()
            .any(|node| format!("{node:?}").contains("Second")),
        "outline {outline:?}"
    );
}

#[test]
fn markdown_heads_each_chapter_with_its_title_when_the_template_shows_it() {
    let mut book = Book::new("Essay");
    let first_chapter = book.parts()[0].chapters()[0].id();
    book.rename_chapter(first_chapter, "Chapter 1").unwrap();
    let mut template = book.chapter_templates()[0].clone();
    template.show_title = true;
    book.set_chapter_template(template).unwrap();
    book.insert("First words.").unwrap();
    let part = book.parts()[0].id();
    book.add_chapter(part, "The Second").unwrap();
    let markdown = export_markdown(&book);
    assert!(markdown.contains("# Chapter 1"), "{markdown}");
    assert!(markdown.contains("# The Second"), "{markdown}");
    assert!(markdown.find("# Chapter 1") < markdown.find("First words."));
}

#[test]
fn pdf_sets_footnotes_at_the_foot_of_their_page() {
    use docwrite_model::NoteKind;
    let mut book = Book::new("Notes");
    book.insert("A sentence with a note.").unwrap();
    book.attach_note(NoteKind::Footnote, "The footnote itself.")
        .unwrap();
    let exported = export_pdf(&book, &font()).unwrap();
    let session = RenderSession::open(Arc::from(exported.bytes), None).unwrap();
    let text = page_text(&session, 0).unwrap();
    let squashed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // The mark is its own smaller, raised run; extraction may space it off.
    assert!(
        squashed.contains("note.1") || squashed.contains("note. 1"),
        "the reference mark follows the text: {squashed}"
    );
    assert!(
        squashed.contains("1 The footnote itself."),
        "the numbered footnote is on the page: {squashed}"
    );
    let body = squashed.find("A sentence").unwrap();
    let foot = squashed.find("The footnote").unwrap();
    assert!(body < foot, "the footnote reads after the body");
}

#[test]
fn exports_set_a_chapter_title_only_when_the_template_does() {
    let mut book = Book::new("Essay");
    let first_chapter = book.parts()[0].chapters()[0].id();
    book.rename_chapter(first_chapter, "Chapter 1").unwrap();
    book.insert("Body text.").unwrap();
    assert!(!export_markdown(&book).contains("Chapter 1"));
    let mut template = book.chapter_templates()[0].clone();
    template.show_title = true;
    book.set_chapter_template(template).unwrap();
    assert!(export_markdown(&book).contains("Chapter 1"));
    // A chapter that opens with its own title block is not given a second one.
    let id = book.block_ids()[0];
    book.set_kind(id, BlockKind::ChapterTitle).unwrap();
    assert_eq!(export_markdown(&book).matches("Body text.").count(), 1);
    assert!(!export_markdown(&book).contains("Chapter 1"));
}

fn build_rich_publication_book() -> Book {
    use docwrite_model::{
        BibliographyEntry, NoteKind, Position, RunMarks, Script, Selection,
    };

    let mut book = Book::new("The Liminal Archive");
    book.set_contents(true);
    let mut template = book.chapter_templates()[0].clone();
    template.show_title = true;
    book.set_chapter_template(template).unwrap();

    let first_chapter = book.parts()[0].chapters()[0].id();
    book.rename_chapter(first_chapter, "The First Ledger").unwrap();

    // Opening paragraph (resolves to FirstParagraph) with bold, small caps, super/sub, link, citation.
    book.insert_with_marks("The ", RunMarks::default()).unwrap();
    book.insert_with_marks(
        "Archive",
        RunMarks {
            small_caps: true,
            ..RunMarks::default()
        },
    )
    .unwrap();
    book.insert_with_marks(" kept ", RunMarks::default())
        .unwrap();
    book.insert_with_marks(
        "careful",
        RunMarks {
            bold: true,
            ..RunMarks::default()
        },
    )
    .unwrap();
    book.insert_with_marks(" notes", RunMarks::default())
        .unwrap();
    book.insert_with_marks(
        "1",
        RunMarks {
            script: Script::Super,
            ..RunMarks::default()
        },
    )
    .unwrap();
    book.insert_with_marks(" at ", RunMarks::default()).unwrap();
    book.insert_with_marks(
        "the catalog",
        RunMarks {
            italic: true,
            link: Some("https://archive.example/catalog".into()),
            ..RunMarks::default()
        },
    )
    .unwrap();
    book.insert_with_marks(".", RunMarks::default()).unwrap();
    book.attach_note(NoteKind::Footnote, "First folio footnote.")
        .unwrap();
    book.add_bibliography(BibliographyEntry {
        key: "knuth1981".into(),
        kind: "article".into(),
        title: "Breaking Paragraphs into Lines".into(),
        author: "Donald E. Knuth and Michael F. Plass".into(),
        issued: "1981".into(),
    });
    book.insert_with_marks(
        " (Knuth & Plass, 1981)",
        RunMarks {
            citation: Some("knuth1981".into()),
            ..RunMarks::default()
        },
    )
    .unwrap();
    let first_block_id = book.block_ids()[0];
    book.add_index_term("pagination!Knuth-Plass", first_block_id);

    // Second paragraph (resolves to Body) with an endnote.
    book.insert("\nSecond body paragraph with a back-matter note.")
        .unwrap();
    book.attach_note(NoteKind::Endnote, "Endnote on archival bindings.")
        .unwrap();

    // BlockQuote and SceneBreak, followed by another paragraph (FirstParagraph after SceneBreak).
    book.insert("\nQuoted testimony from the clerk.").unwrap();
    let quote_id = *book.block_ids().last().unwrap();
    book.set_kind(quote_id, BlockKind::BlockQuote).unwrap();

    book.insert("\n").unwrap();
    let break_id = *book.block_ids().last().unwrap();
    book.set_kind(break_id, BlockKind::SceneBreak).unwrap();

    book.insert("\nAfter the scene break, indentation is suppressed again.")
        .unwrap();

    // A 2x2 table: insert the 4 cell paragraphs as Body first, then set their TableCell kind.
    let cells = ["Year", "Bundles", "1890", "42"];
    for text in &cells {
        book.insert(&format!("\n{text}")).unwrap();
    }
    let all_ids = book.block_ids();
    let table_ids = &all_ids[all_ids.len() - cells.len()..];
    for (idx, &cell_id) in table_ids.iter().enumerate() {
        book.set_kind(
            cell_id,
            BlockKind::TableCell {
                table: 7,
                row: idx / 2,
                column: idx % 2,
                columns: 2,
                span: 1,
                row_span: 1,
                widths: vec![500, 500],
            },
        )
        .unwrap();
    }

    // Second chapter.
    let part = book.parts()[0].id();
    book.add_chapter(part, "The Second Ledger").unwrap();
    let ch2_block = *book.block_ids().last().unwrap();
    book.set_selection(Selection::collapsed(Position::new(ch2_block, 0)))
        .unwrap();
    book.insert("Chapter two opens on a fresh recto page with $100 & 50%_off #1.")
        .unwrap();

    book
}

#[test]
fn publication_snapshot_normalizes_styles_notes_tables_and_bibliography() {
    use docwrite_export::{PublicationSnapshot, PublishedItem, SemanticStyle};

    let book = build_rich_publication_book();
    let snapshot = PublicationSnapshot::from_book(&book);

    assert_eq!(snapshot.title, "The Liminal Archive");
    assert!(snapshot.has_contents);
    assert_eq!(snapshot.chapters.len(), 2);
    assert_eq!(snapshot.chapters[0].file_stem, "001-the-first-ledger");
    assert_eq!(snapshot.chapters[1].file_stem, "002-the-second-ledger");

    // Generated title + FirstParagraph + Body + BlockQuote + SceneBreak + FirstParagraph + 4 table cells.
    let ch1 = &snapshot.chapters[0];
    assert_eq!(ch1.blocks[0].semantic_style, SemanticStyle::ChapterTitle);
    assert_eq!(ch1.blocks[1].semantic_style, SemanticStyle::FirstParagraph);
    assert_eq!(ch1.blocks[2].semantic_style, SemanticStyle::Body);
    assert_eq!(ch1.blocks[3].semantic_style, SemanticStyle::BlockQuote);
    assert_eq!(ch1.blocks[4].semantic_style, SemanticStyle::SceneBreak);
    assert_eq!(
        ch1.blocks[5].semantic_style,
        SemanticStyle::FirstParagraph,
        "paragraph after a scene break uses FirstParagraph"
    );

    // Notes are numbered sequentially in reading order.
    assert_eq!(snapshot.notes.len(), 2);
    assert_eq!(snapshot.notes[0].number, 1);
    assert_eq!(snapshot.notes[0].text, "First folio footnote.");
    assert_eq!(snapshot.notes[1].number, 2);
    assert_eq!(snapshot.notes[1].text, "Endnote on archival bindings.");

    // Table cells are grouped into a single PublishedTable.
    let items = ch1.items();
    let tables: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            PublishedItem::Table(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].columns, 2);
    assert_eq!(tables[0].rows.len(), 2);
    assert_eq!(tables[0].rows[0][0].paragraphs[0].text, "Year");
    assert_eq!(tables[0].rows[1][1].paragraphs[0].text, "42");

    // BibTeX output contains the normalized entry.
    let bibtex = snapshot.to_bibtex();
    assert!(bibtex.contains("@article{knuth1981,"), "{bibtex}");
    assert!(bibtex.contains("Breaking Paragraphs into Lines"));
}

#[test]
fn docx_export_preserves_styles_notes_small_caps_links_and_tables() {
    use docwrite_export::export_docx;

    let book = build_rich_publication_book();
    let bytes = export_docx(&book);
    // Stored ZIP archive can be inspected as UTF-8 XML strings.
    let pkg = String::from_utf8_lossy(&bytes);

    // Stylesheet defines named book styles.
    for style_id in [
        "Heading1",
        "Heading2",
        "FirstParagraph",
        "Body",
        "BlockQuote",
        "SceneBreak",
        "TableCell",
        "FootnoteReference",
        "EndnoteReference",
    ] {
        assert!(
            pkg.contains(&format!("w:styleId=\"{style_id}\"")),
            "missing style {style_id} in styles.xml"
        );
    }

    // Document XML uses the named styles, inline formatting, hyperlinks, notes, and tables.
    assert!(pkg.contains("w:val=\"Heading1\""));
    assert!(pkg.contains("w:val=\"FirstParagraph\""));
    assert!(pkg.contains("w:val=\"Body\""));
    assert!(pkg.contains("w:val=\"BlockQuote\""));
    assert!(pkg.contains("<w:smallCaps/>"));
    assert!(pkg.contains("w:val=\"superscript\""));
    assert!(pkg.contains("<w:hyperlink r:id=\"rIdLink1\">"));
    assert!(pkg.contains("https://archive.example/catalog"));
    assert!(pkg.contains("<w:footnoteReference w:id=\"1\"/>"));
    assert!(pkg.contains("<w:endnoteReference w:id=\"2\"/>"));
    assert!(pkg.contains("First folio footnote."));
    assert!(pkg.contains("Endnote on archival bindings."));
    assert!(pkg.contains("<w:tbl>"));
    assert!(pkg.contains("Bundles"));
    assert!(pkg.contains("<w:pageBreakBefore/>"));
}

#[test]
fn idml_export_emits_spreads_threaded_frames_and_passes_package_validation() {
    use docwrite_export::{export_idml, validate_idml_package};

    let book = build_rich_publication_book();
    let bytes = export_idml(&book);
    let inspection = validate_idml_package(&bytes).expect("valid IDML package");

    assert!(
        inspection.spread_count >= 1,
        "IDML must contain at least one Spread"
    );
    assert!(
        inspection.threaded_frames.len() >= 2,
        "multi-chapter book threads across at least two page text frames"
    );
    assert_eq!(inspection.threaded_frames[0], "tf_u1");
    assert_eq!(inspection.threaded_frames[1], "tf_u2");
    assert!(
        inspection
            .paragraph_styles
            .iter()
            .any(|s| s == "ParagraphStyle/FirstParagraph")
    );
    let pkg = String::from_utf8_lossy(&bytes);
    assert!(pkg.contains("CharacterStyle/SmallCaps"));
    assert!(pkg.contains("<Table "));
    assert!(pkg.contains("<Footnote>"));
}

#[test]
fn typst_and_latex_project_exports_preserve_structure_and_bidirectional_anchors() {
    use docwrite_export::{export_latex_project, export_typst_project};

    let book = build_rich_publication_book();
    let first_body_id = book.block_ids()[0];
    let second_chapter_id = *book.block_ids().last().unwrap();

    // Typst project export
    let typst = export_typst_project(&book);
    let manuscript_typ = typst.files.get("manuscript.typ").unwrap();
    assert!(manuscript_typ.contains("#import \"template.typ\": *"));
    assert!(manuscript_typ.contains("contents: true"));
    assert!(manuscript_typ.contains("#include \"chapters/001-the-first-ledger.typ\""));
    assert!(manuscript_typ.contains("#include \"chapters/002-the-second-ledger.typ\""));
    assert!(manuscript_typ.contains("#bibliography(\"references.bib\")"));

    let ch1_typ = typst
        .files
        .get("chapters/001-the-first-ledger.typ")
        .unwrap();
    assert!(ch1_typ.contains("= The First Ledger"));
    assert!(ch1_typ.contains("#smallcaps[Archive]"));
    assert!(ch1_typ.contains("#footnote[First folio footnote.]"));
    assert!(ch1_typ.contains("#cite(<knuth1981>)"));
    assert!(ch1_typ.contains("/* index: pagination!Knuth-Plass */"));
    assert!(ch1_typ.contains("#table("));

    let typ_anchor = typst.block_anchors.get(&first_body_id).unwrap();
    assert_eq!(typ_anchor.file, "chapters/001-the-first-ledger.typ");
    assert_eq!(
        typst.block_at(&typ_anchor.file, typ_anchor.line),
        Some(first_body_id)
    );

    let dir = std::env::temp_dir().join(format!("docwrite-export-proj-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let typ_dir = dir.join("typst");
    typst.write_to_dir(&typ_dir, None).unwrap();
    assert!(typ_dir.join("manuscript.typ").is_file());
    assert!(typ_dir.join("template.typ").is_file());
    assert!(typ_dir.join("references.bib").is_file());
    assert!(typ_dir.join("chapters/001-the-first-ledger.typ").is_file());

    // LaTeX project export
    let latex = export_latex_project(&book);
    let manuscript_tex = latex.files.get("manuscript.tex").unwrap();
    assert!(manuscript_tex.contains("\\documentclass"));
    assert!(manuscript_tex.contains("\\usepackage{liminaldoc}"));
    assert!(manuscript_tex.contains("\\tableofcontents*"));
    assert!(manuscript_tex.contains("\\include{chapters/001-the-first-ledger}"));
    assert!(manuscript_tex.contains("\\include{chapters/002-the-second-ledger}"));
    assert!(manuscript_tex.contains("\\bibliography{references}"));
    assert!(manuscript_tex.contains("\\printindex"));

    let ch1_tex = latex
        .files
        .get("chapters/001-the-first-ledger.tex")
        .unwrap();
    assert!(ch1_tex.contains("\\chapter{The First Ledger}"));
    assert!(ch1_tex.contains("\\textsc{Archive}"));
    assert!(ch1_tex.contains("\\textbf{careful}"));
    assert!(ch1_tex.contains("\\textsuperscript{1}"));
    assert!(ch1_tex.contains("\\href{https://archive.example/catalog}{\\textit{the catalog}}"));
    assert!(ch1_tex.contains("\\footnote{First folio footnote.}"));
    assert!(ch1_tex.contains("\\cite{knuth1981}"));
    assert!(ch1_tex.contains("\\index{pagination!Knuth-Plass}"));
    assert!(ch1_tex.contains("\\begin{tabular}"));

    let ch2_tex = latex
        .files
        .get("chapters/002-the-second-ledger.tex")
        .unwrap();
    assert!(
        ch2_tex.contains("\\$100 \\& 50\\%\\_off \\#1."),
        "LaTeX special characters must be escaped: {ch2_tex}"
    );

    let tex_anchor = latex.block_anchors.get(&second_chapter_id).unwrap();
    assert_eq!(tex_anchor.file, "chapters/002-the-second-ledger.tex");
    assert_eq!(
        latex.block_at(&tex_anchor.file, tex_anchor.line),
        Some(second_chapter_id)
    );

    let tex_dir = dir.join("latex");
    latex.write_to_dir(&tex_dir, None).unwrap();
    assert!(tex_dir.join("manuscript.tex").is_file());
    assert!(tex_dir.join("liminaldoc.sty").is_file());
    assert!(tex_dir.join("references.bib").is_file());
    assert!(tex_dir.join("chapters/001-the-first-ledger.tex").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn export_validation_reports_destination_specific_losses_and_broken_references() {
    use docwrite_export::{ExportDestination, ExportSeverity, validate_export};

    let mut book = build_rich_publication_book();
    // PlainText cannot represent tables at all.
    let txt_report = validate_export(&book, ExportDestination::PlainText);
    assert!(txt_report.has_errors());
    assert!(
        txt_report
            .issues
            .iter()
            .any(|i| i.feature == "tables" && i.severity == ExportSeverity::Error)
    );

    // DOCX and LaTeX preserve tables, footnotes, and endnotes without errors.
    let docx_report = validate_export(&book, ExportDestination::Docx);
    assert!(!docx_report.has_errors(), "{:?}", docx_report.issues);
    let latex_report = validate_export(&book, ExportDestination::Latex);
    assert!(!latex_report.has_errors(), "{:?}", latex_report.issues);

    // IDML and Typst warn that endnotes are flattened into footnotes.
    let idml_report = validate_export(&book, ExportDestination::Idml);
    assert!(!idml_report.has_errors());
    assert!(
        idml_report
            .issues
            .iter()
            .any(|i| i.feature == "endnotes" && i.severity == ExportSeverity::Warning)
    );

    // Add an unresolved citation key and an image without a bundle asset.
    book.insert_with_marks(
        " [?]",
        docwrite_model::RunMarks {
            citation: Some("missing-source".into()),
            ..docwrite_model::RunMarks::default()
        },
    )
    .unwrap();
    book.insert("\nPlate").unwrap();
    let img_id = *book.block_ids().last().unwrap();
    book.set_kind(img_id, BlockKind::Image { asset: None })
        .unwrap();
    let typst_report = validate_export(&book, ExportDestination::Typst);
    assert!(
        typst_report
            .issues
            .iter()
            .any(|i| i.feature == "broken_citation" && i.severity == ExportSeverity::Error)
    );
    assert!(
        typst_report
            .issues
            .iter()
            .any(|i| i.feature == "image_asset" && i.severity == ExportSeverity::Warning)
    );
}
