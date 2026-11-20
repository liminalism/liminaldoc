//! Styled DOCX export for editorial workflows and Adobe InDesign import.
//!
//! Produces a clean OpenXML (`.docx`) package from a [`PublicationSnapshot`]
//! with named paragraph and character styles, chapter boundaries, real Word
//! footnotes and endnotes, inline formatting (bold, italic, small caps,
//! super/subscript, hyperlinks, citations), and structured tables.

use docwrite_model::{Align, BlockKind, Book, NoteKind, Script};

use crate::idml::{xml_attr_escape, xml_escape, zip_stored};
use crate::snapshot::{
    PublicationSnapshot, PublishedBlock, PublishedItem, PublishedTable, SemanticStyle,
};

/// Export `book` as a styled `.docx` OpenXML package.
pub fn export_docx(book: &Book) -> Vec<u8> {
    let snapshot = PublicationSnapshot::from_book(book);
    export_docx_snapshot(&snapshot)
}

/// Export an already-normalized [`PublicationSnapshot`] as a `.docx` package.
pub fn export_docx_snapshot(snapshot: &PublicationSnapshot) -> Vec<u8> {
    let mut hyperlinks: Vec<String> = Vec::new();
    let mut body_xml = String::new();

    for (chap_idx, chapter) in snapshot.chapters.iter().enumerate() {
        let mut need_page_break = chap_idx > 0;
        let starts_with_title = chapter
            .blocks
            .first()
            .is_some_and(|b| b.semantic_style == SemanticStyle::ChapterTitle);

        // If the chapter has metadata title and no explicit/generated ChapterTitle block,
        // emit a Heading1 paragraph for the chapter boundary in the DOCX manuscript.
        if !chapter.title.is_empty() && !starts_with_title {
            body_xml.push_str("<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/>");
            if need_page_break {
                body_xml.push_str("<w:pageBreakBefore/>");
                need_page_break = false;
            }
            body_xml.push_str("</w:pPr><w:r><w:t xml:space=\"preserve\">");
            body_xml.push_str(&xml_escape(&chapter.title));
            body_xml.push_str("</w:t></w:r></w:p>");
        }

        for item in chapter.items() {
            match item {
                PublishedItem::Block(block) => {
                    write_paragraph_xml(
                        &block,
                        need_page_break,
                        &mut hyperlinks,
                        &mut body_xml,
                    );
                    need_page_break = false;
                }
                PublishedItem::Table(table) => {
                    if need_page_break {
                        body_xml.push_str("<w:p><w:pPr><w:pageBreakBefore/></w:pPr></w:p>");
                        need_page_break = false;
                    }
                    write_table_xml(&table, &mut hyperlinks, &mut body_xml);
                }
            }
        }
    }

    let primary = &snapshot.primary_master;
    let w_twips = (primary.width_pt * 20.0).round() as u32;
    let h_twips = (primary.height_pt * 20.0).round() as u32;
    let top_twips = (primary.margin_top * 20.0).round() as u32;
    let bottom_twips = (primary.margin_bottom * 20.0).round() as u32;
    let inner_twips = (primary.margin_inner * 20.0).round() as u32;
    let outer_twips = (primary.margin_outer * 20.0).round() as u32;

    let document_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
<w:body>{body_xml}<w:sectPr><w:pgSz w:w="{w_twips}" w:h="{h_twips}"/><w:pgMar w:top="{top_twips}" w:right="{outer_twips}" w:bottom="{bottom_twips}" w:left="{inner_twips}" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr></w:body>
</w:document>"#
    );

    let styles_xml = build_styles_xml(snapshot);
    let footnotes_xml = build_notes_xml(snapshot, NoteKind::Footnote);
    let endnotes_xml = build_notes_xml(snapshot, NoteKind::Endnote);
    let doc_rels_xml = build_document_rels_xml(&hyperlinks);
    let root_rels_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" Target="docProps/core.xml"/>
</Relationships>"#;
    let core_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
<dc:title>{}</dc:title>
</cp:coreProperties>"#,
        xml_escape(&snapshot.title)
    );
    let content_types_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
<Override PartName="/word/footnotes.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml"/>
<Override PartName="/word/endnotes.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml"/>
<Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>
</Types>"#;

    zip_stored(&[
        ("[Content_Types].xml", content_types_xml.as_bytes()),
        ("_rels/.rels", root_rels_xml.as_bytes()),
        ("docProps/core.xml", core_xml.as_bytes()),
        ("word/_rels/document.xml.rels", doc_rels_xml.as_bytes()),
        ("word/document.xml", document_xml.as_bytes()),
        ("word/styles.xml", styles_xml.as_bytes()),
        ("word/footnotes.xml", footnotes_xml.as_bytes()),
        ("word/endnotes.xml", endnotes_xml.as_bytes()),
    ])
}

fn docx_style_id(semantic: SemanticStyle) -> &'static str {
    match semantic {
        SemanticStyle::ChapterTitle => "Heading1",
        SemanticStyle::Subhead => "Heading2",
        SemanticStyle::FirstParagraph => "FirstParagraph",
        SemanticStyle::Body => "Body",
        SemanticStyle::BlockQuote => "BlockQuote",
        SemanticStyle::Epigraph => "Epigraph",
        SemanticStyle::Image => "Image",
        SemanticStyle::Caption => "Caption",
        SemanticStyle::Verse => "Verse",
        SemanticStyle::BibliographyEntry => "Bibliography",
        SemanticStyle::SceneBreak => "SceneBreak",
        SemanticStyle::TableCell => "TableCell",
    }
}

fn justification_val(align: Align) -> &'static str {
    match align {
        Align::Left => "left",
        Align::Justify => "both",
        Align::Center => "center",
        Align::Right => "right",
    }
}

fn write_paragraph_xml(
    block: &PublishedBlock,
    page_break_before: bool,
    hyperlinks: &mut Vec<String>,
    out: &mut String,
) {
    out.push_str("<w:p><w:pPr>");
    let style_id = docx_style_id(block.semantic_style);
    out.push_str(&format!("<w:pStyle w:val=\"{style_id}\"/>"));
    if page_break_before {
        out.push_str("<w:pageBreakBefore/>");
    }
    if let Some(align) = block.align {
        out.push_str(&format!("<w:jc w:val=\"{}\"/>", justification_val(align)));
    }
    out.push_str("</w:pPr>");

    if matches!(block.kind, BlockKind::SceneBreak) && block.text.trim().is_empty() {
        out.push_str("<w:r><w:t>* * *</w:t></w:r>");
    } else if let BlockKind::Image { asset } = &block.kind {
        let asset_name = asset.as_deref().unwrap_or("assets/image");
        let label = if block.text.is_empty() {
            format!("[Image: {asset_name}]")
        } else {
            format!("[Image: {asset_name} — {}]", block.text)
        };
        out.push_str("<w:r><w:t xml:space=\"preserve\">");
        out.push_str(&xml_escape(&label));
        out.push_str("</w:t></w:r>");
    } else if block.runs.is_empty() {
        if !block.text.is_empty() {
            out.push_str("<w:r><w:t xml:space=\"preserve\">");
            out.push_str(&xml_escape(&block.text));
            out.push_str("</w:t></w:r>");
        }
    } else {
        let chars: Vec<char> = block.text.chars().collect();
        for run in &block.runs {
            let piece: String = chars
                .get(run.start..run.end.min(chars.len()))
                .map_or_else(String::new, |slice| slice.iter().collect());
            if piece.is_empty() {
                continue;
            }
            let mut rpr = String::new();
            if run.marks.bold {
                rpr.push_str("<w:b/>");
            }
            if run.marks.italic {
                rpr.push_str("<w:i/>");
            }
            if run.marks.small_caps {
                rpr.push_str("<w:smallCaps/>");
            }
            match run.marks.script {
                Script::Normal => {}
                Script::Super => rpr.push_str("<w:vertAlign w:val=\"superscript\"/>"),
                Script::Sub => rpr.push_str("<w:vertAlign w:val=\"subscript\"/>"),
            }
            if let Some(lang) = &run.marks.language
                && !lang.is_empty()
            {
                rpr.push_str(&format!("<w:lang w:val=\"{}\"/>", xml_attr_escape(lang)));
            }
            if run.marks.citation.is_some() {
                rpr.push_str("<w:rStyle w:val=\"Citation\"/>");
            }

            let mut run_xml = String::from("<w:r>");
            if !rpr.is_empty() {
                run_xml.push_str("<w:rPr>");
                run_xml.push_str(&rpr);
                run_xml.push_str("</w:rPr>");
            }
            run_xml.push_str("<w:t xml:space=\"preserve\">");
            run_xml.push_str(&xml_escape(&piece));
            run_xml.push_str("</w:t></w:r>");

            if let Some(url) = &run.marks.link
                && !url.is_empty()
            {
                let rel_idx = match hyperlinks.iter().position(|u| u == url) {
                    Some(existing) => existing + 1,
                    None => {
                        hyperlinks.push(url.clone());
                        hyperlinks.len()
                    }
                };
                out.push_str(&format!(
                    "<w:hyperlink r:id=\"rIdLink{rel_idx}\">{run_xml}</w:hyperlink>"
                ));
            } else {
                out.push_str(&run_xml);
            }
        }
    }

    if let Some(note) = &block.note {
        match note.kind {
            NoteKind::Footnote => {
                out.push_str(&format!(
                    "<w:r><w:rPr><w:rStyle w:val=\"FootnoteReference\"/><w:vertAlign w:val=\"superscript\"/></w:rPr><w:footnoteReference w:id=\"{}\"/></w:r>",
                    note.number
                ));
            }
            NoteKind::Endnote => {
                out.push_str(&format!(
                    "<w:r><w:rPr><w:rStyle w:val=\"EndnoteReference\"/><w:vertAlign w:val=\"superscript\"/></w:rPr><w:endnoteReference w:id=\"{}\"/></w:r>",
                    note.number
                ));
            }
        }
    }

    out.push_str("</w:p>");
}

fn write_table_xml(table: &PublishedTable, hyperlinks: &mut Vec<String>, out: &mut String) {
    out.push_str("<w:tbl><w:tblPr><w:tblW w:w=\"0\" w:type=\"auto\"/></w:tblPr><w:tblGrid>");
    for col in 0..table.columns {
        let w_milli_pt = table.widths.get(col).copied().unwrap_or(108_000);
        let w_twips = (f64::from(w_milli_pt) / 1000.0 * 20.0).round() as u32;
        out.push_str(&format!("<w:gridCol w:w=\"{}\"/>", w_twips.max(200)));
    }
    out.push_str("</w:tblGrid>");
    for row in &table.rows {
        out.push_str("<w:tr>");
        for cell in row {
            out.push_str("<w:tc><w:tcPr>");
            if cell.col_span > 1 {
                out.push_str(&format!("<w:gridSpan w:val=\"{}\"/>", cell.col_span));
            }
            out.push_str("</w:tcPr>");
            if cell.paragraphs.is_empty() {
                out.push_str("<w:p/>");
            } else {
                for para in &cell.paragraphs {
                    write_paragraph_xml(para, false, hyperlinks, out);
                }
            }
            out.push_str("</w:tc>");
        }
        out.push_str("</w:tr>");
    }
    out.push_str("</w:tbl>");
}

fn build_notes_xml(snapshot: &PublicationSnapshot, kind: NoteKind) -> String {
    let (root_tag, item_tag, ref_tag, text_style, ref_style) = match kind {
        NoteKind::Footnote => (
            "w:footnotes",
            "w:footnote",
            "w:footnoteRef",
            "FootnoteText",
            "FootnoteReference",
        ),
        NoteKind::Endnote => (
            "w:endnotes",
            "w:endnote",
            "w:endnoteRef",
            "EndnoteText",
            "EndnoteReference",
        ),
    };
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <{root_tag} xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\n\
         <{item_tag} w:type=\"separator\" w:id=\"-1\"><w:p><w:r><w:separator/></w:r></w:p></{item_tag}>\n\
         <{item_tag} w:type=\"continuationSeparator\" w:id=\"0\"><w:p><w:r><w:continuationSeparator/></w:r></w:p></{item_tag}>\n"
    );
    for note in snapshot.notes.iter().filter(|n| n.kind == kind) {
        xml.push_str(&format!(
            "<{item_tag} w:id=\"{id}\"><w:p><w:pPr><w:pStyle w:val=\"{text_style}\"/></w:pPr>\
             <w:r><w:rPr><w:rStyle w:val=\"{ref_style}\"/><w:vertAlign w:val=\"superscript\"/></w:rPr><{ref_tag}/></w:r>\
             <w:r><w:t xml:space=\"preserve\"> {body}</w:t></w:r></w:p></{item_tag}>\n",
            id = note.number,
            body = xml_escape(&note.text),
        ));
    }
    xml.push_str(&format!("</{root_tag}>"));
    xml
}

fn build_document_rels_xml(hyperlinks: &[String]) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
<Relationship Id="rIdFootnotes" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
<Relationship Id="rIdEndnotes" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/endnotes" Target="endnotes.xml"/>
"#,
    );
    for (idx, url) in hyperlinks.iter().enumerate() {
        xml.push_str(&format!(
            "<Relationship Id=\"rIdLink{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"{}\" TargetMode=\"External\"/>\n",
            idx + 1,
            xml_attr_escape(url)
        ));
    }
    xml.push_str("</Relationships>");
    xml
}

fn build_styles_xml(snapshot: &PublicationSnapshot) -> String {
    let body = snapshot.style("Body");
    let first_par = snapshot.style("First Paragraph");
    let chap_title = snapshot.style("Chapter Title");
    let subhead = snapshot.style("Subhead");
    let quote = snapshot.style("Block Quote");
    let epigraph = snapshot.style("Epigraph");
    let caption = snapshot.style("Caption");
    let verse = snapshot.style("Verse");
    let bib = snapshot.style("Bibliography");

    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
"#,
    );
    let push_par_style = |xml: &mut String,
                          id: &str,
                          name: &str,
                          based_on: Option<&str>,
                          style: &docwrite_model::ParagraphStyle,
                          is_default: bool| {
        let def_attr = if is_default { " w:default=\"1\"" } else { "" };
        let half_pts = (style.size_pt * 2.0).round() as u32;
        let line_twips = (style.leading_pt * 20.0).round() as u32;
        let first_twips = (style.first_indent_pt.max(0.0) * 20.0).round() as u32;
        let left_twips = (style.left_indent_pt.max(0.0) * 20.0).round() as u32;
        let right_twips = (style.right_indent_pt.max(0.0) * 20.0).round() as u32;
        let before_twips = (style.space_before_pt.max(0.0) * 20.0).round() as u32;
        let after_twips = (style.space_after_pt.max(0.0) * 20.0).round() as u32;
        let jc = justification_val(style.align);

        xml.push_str(&format!(
            "<w:style w:type=\"paragraph\" w:styleId=\"{id}\"{def_attr}><w:name w:val=\"{name}\"/>"
        ));
        if let Some(base) = based_on {
            xml.push_str(&format!("<w:basedOn w:val=\"{base}\"/>"));
        }
        xml.push_str(&format!(
            "<w:pPr><w:spacing w:before=\"{before_twips}\" w:after=\"{after_twips}\" w:line=\"{line_twips}\" w:lineRule=\"exact\"/>\
             <w:ind w:left=\"{left_twips}\" w:right=\"{right_twips}\" w:firstLine=\"{first_twips}\"/>\
             <w:jc w:val=\"{jc}\"/></w:pPr><w:rPr><w:sz w:val=\"{half_pts}\"/>"
        ));
        if style.bold {
            xml.push_str("<w:b/>");
        }
        if style.italic {
            xml.push_str("<w:i/>");
        }
        if style.small_caps {
            xml.push_str("<w:smallCaps/>");
        }
        xml.push_str("</w:rPr></w:style>\n");
    };

    push_par_style(&mut xml, "Body", "Body", None, &body, true);
    push_par_style(
        &mut xml,
        "FirstParagraph",
        "First Paragraph",
        Some("Body"),
        &first_par,
        false,
    );
    push_par_style(
        &mut xml,
        "Heading1",
        "heading 1",
        Some("Body"),
        &chap_title,
        false,
    );
    push_par_style(
        &mut xml,
        "ChapterTitle",
        "Chapter Title",
        Some("Heading1"),
        &chap_title,
        false,
    );
    push_par_style(
        &mut xml,
        "Heading2",
        "heading 2",
        Some("Body"),
        &subhead,
        false,
    );
    push_par_style(
        &mut xml,
        "Subhead",
        "Subhead",
        Some("Heading2"),
        &subhead,
        false,
    );
    push_par_style(
        &mut xml,
        "BlockQuote",
        "Block Quote",
        Some("Body"),
        &quote,
        false,
    );
    push_par_style(
        &mut xml,
        "Epigraph",
        "Epigraph",
        Some("Body"),
        &epigraph,
        false,
    );
    push_par_style(&mut xml, "Caption", "Caption", Some("Body"), &caption, false);
    push_par_style(&mut xml, "Image", "Image", Some("Caption"), &caption, false);
    push_par_style(&mut xml, "Verse", "Verse", Some("Body"), &verse, false);
    push_par_style(
        &mut xml,
        "Bibliography",
        "Bibliography",
        Some("Body"),
        &bib,
        false,
    );
    push_par_style(
        &mut xml,
        "SceneBreak",
        "Scene Break",
        Some("Body"),
        &caption,
        false,
    );
    push_par_style(
        &mut xml,
        "TableCell",
        "Table Cell",
        Some("Body"),
        &first_par,
        false,
    );

    xml.push_str(
        r#"<w:style w:type="paragraph" w:styleId="FootnoteText"><w:name w:val="footnote text"/><w:basedOn w:val="Body"/><w:rPr><w:sz w:val="20"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="EndnoteText"><w:name w:val="endnote text"/><w:basedOn w:val="Body"/><w:rPr><w:sz w:val="20"/></w:rPr></w:style>
<w:style w:type="character" w:styleId="FootnoteReference"><w:name w:val="footnote reference"/><w:rPr><w:vertAlign w:val="superscript"/></w:rPr></w:style>
<w:style w:type="character" w:styleId="EndnoteReference"><w:name w:val="endnote reference"/><w:rPr><w:vertAlign w:val="superscript"/></w:rPr></w:style>
<w:style w:type="character" w:styleId="Citation"><w:name w:val="Citation"/></w:style>
</w:styles>"#,
    );
    xml
}
