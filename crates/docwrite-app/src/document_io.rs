//! Text-focused imports. The canonical editable format remains `.legebook`.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use docwrite_model::{BlockKind, Book, RunMarks};
use quick_xml::Reader;
use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};
use zip::ZipArchive;

const MAX_IMPORT_BYTES: u64 = 32 * 1024 * 1024;

/// One styled run of an imported paragraph.
struct Span {
    text: String,
    bold: bool,
    italic: bool,
}

struct Paragraph {
    spans: Vec<Span>,
    heading: bool,
}

impl Paragraph {
    fn plain(text: String, heading: bool) -> Self {
        Self {
            spans: vec![Span {
                text,
                bold: false,
                italic: false,
            }],
            heading,
        }
    }

    fn text(&self) -> String {
        self.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<Vec<_>>()
            .join("")
    }
}

pub(crate) fn import_book(path: &Path) -> Result<Book, String> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension == "pages" {
        return crate::pages::import(path);
    }
    let paragraphs = match extension.as_str() {
        "txt" => plain_paragraphs(&read_limited(File::open(path).map_err(io_error)?)?),
        "md" | "markdown" => {
            markdown_paragraphs(&read_limited(File::open(path).map_err(io_error)?)?)
        }
        "odt" => package_paragraphs(path, "content.xml")?,
        "docx" => docx_paragraphs(path)?,
        "doc" => {
            return Err("legacy .doc is unsupported; convert it to .docx or .odt first".into());
        }
        _ => return Err(format!("unsupported document format: {}", path.display())),
    };
    let title = path
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Untitled".into());
    let mut book = Book::new(title);
    let plain = paragraphs
        .iter()
        .flat_map(|paragraph| paragraph.spans.iter())
        .all(|span| !span.bold && !span.italic);
    if plain {
        let text = paragraphs
            .iter()
            .map(|paragraph| paragraph.text())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            book.insert(&text).map_err(model_error)?;
        }
    } else {
        for (index, paragraph) in paragraphs.iter().enumerate() {
            if index > 0 {
                book.insert("\n").map_err(model_error)?;
            }
            for span in &paragraph.spans {
                if span.text.is_empty() {
                    continue;
                }
                let marks = RunMarks {
                    bold: span.bold,
                    italic: span.italic,
                    ..RunMarks::default()
                };
                book.insert_with_marks(&span.text, marks)
                    .map_err(model_error)?;
            }
        }
    }
    let ids = book.block_ids();
    for (index, paragraph) in paragraphs.iter().enumerate() {
        if paragraph.heading
            && let Some(id) = ids.get(index)
        {
            book.set_kind(*id, BlockKind::Subhead)
                .map_err(model_error)?;
        }
    }
    if let Some(&first) = ids.first() {
        let _ = book.set_selection(docwrite_model::Selection::collapsed(
            docwrite_model::Position::new(first, 0),
        ));
    }
    Ok(book)
}

fn docx_paragraphs(path: &Path) -> Result<Vec<Paragraph>, String> {
    if std::fs::metadata(path).map_err(io_error)?.len() > MAX_IMPORT_BYTES {
        return Err("DOCX package exceeds the 32 MiB import limit".into());
    }
    let file = File::open(path).map_err(io_error)?;
    let mut archive = ZipArchive::new(file).map_err(|err| err.to_string())?;
    let xml = archive
        .by_name("word/document.xml")
        .map_err(|_| format!("{} is missing word/document.xml", path.display()))?;
    let xml = read_limited(xml)?;
    docx_xml_paragraphs(&xml)
}

fn attr_value(tag: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    tag.attributes().flatten().find_map(|attr| {
        (local_name(attr.key.as_ref()) == name)
            .then(|| String::from_utf8_lossy(&attr.value).into_owned())
    })
}

fn toggle_attr_enabled(tag: &BytesStart<'_>) -> bool {
    match attr_value(tag, b"val") {
        Some(val) => !matches!(val.to_ascii_lowercase().as_str(), "false" | "0" | "off"),
        None => true,
    }
}

/// Parse a WordprocessingML `word/document.xml` stream into paragraphs and styled spans.
fn docx_xml_paragraphs(xml: &str) -> Result<Vec<Paragraph>, String> {
    #[derive(Default)]
    struct RunState {
        bold: bool,
        italic: bool,
        in_rpr: bool,
        in_t: bool,
        text: String,
    }

    let mut reader = Reader::from_str(xml);
    let mut paragraphs = Vec::new();
    let mut current_para: Option<Paragraph> = None;
    let mut current_run: Option<RunState> = None;

    let apply_tag = |tag: &BytesStart<'_>,
                     is_start: bool,
                     para: &mut Option<Paragraph>,
                     run: &mut Option<RunState>| {
        let qname = tag.name();
        let name = local_name(qname.as_ref());
        match name {
            b"p" if is_start && para.is_none() => {
                *para = Some(Paragraph {
                    spans: Vec::new(),
                    heading: false,
                });
            }
            b"pStyle" => {
                if let Some(p) = para
                    && let Some(val) = attr_value(tag, b"val")
                {
                    let lower = val.to_ascii_lowercase();
                    if lower.starts_with("heading") || lower == "subhead" {
                        p.heading = true;
                    }
                }
            }
            b"r" if is_start && para.is_some() => {
                *run = Some(RunState::default());
            }
            b"rPr" if is_start => {
                if let Some(r) = run {
                    r.in_rpr = true;
                }
            }
            b"b" => {
                if let Some(r) = run
                    && r.in_rpr
                {
                    r.bold = toggle_attr_enabled(tag);
                }
            }
            b"i" => {
                if let Some(r) = run
                    && r.in_rpr
                {
                    r.italic = toggle_attr_enabled(tag);
                }
            }
            b"t" if is_start => {
                if let Some(r) = run {
                    r.in_t = true;
                }
            }
            _ => {}
        }
    };

    loop {
        match reader.read_event().map_err(|err| err.to_string())? {
            Event::Start(tag) => {
                apply_tag(&tag, true, &mut current_para, &mut current_run);
            }
            Event::Empty(tag) => {
                apply_tag(&tag, false, &mut current_para, &mut current_run);
            }
            Event::Text(text) => {
                if let Some(r) = &mut current_run
                    && r.in_t
                {
                    let decoded = text.decode().map_err(|err| err.to_string())?;
                    r.text
                        .push_str(&unescape(&decoded).map_err(|err| err.to_string())?);
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(r) = &mut current_run
                    && r.in_t
                {
                    let entity =
                        format!("&{};", reference.decode().map_err(|err| err.to_string())?);
                    r.text
                        .push_str(&unescape(&entity).map_err(|err| err.to_string())?);
                }
            }
            Event::CData(text) => {
                if let Some(r) = &mut current_run
                    && r.in_t
                {
                    r.text
                        .push_str(&text.decode().map_err(|err| err.to_string())?);
                }
            }
            Event::End(tag) => match local_name(tag.name().as_ref()) {
                b"t" => {
                    if let Some(r) = &mut current_run {
                        r.in_t = false;
                    }
                }
                b"rPr" => {
                    if let Some(r) = &mut current_run {
                        r.in_rpr = false;
                    }
                }
                b"r" => {
                    if let (Some(p), Some(r)) = (&mut current_para, current_run.take())
                        && !r.text.is_empty()
                    {
                        p.spans.push(Span {
                            text: r.text,
                            bold: r.bold,
                            italic: r.italic,
                        });
                    }
                }
                b"p" => {
                    if let Some(mut p) = current_para.take() {
                        if p.spans.is_empty() {
                            p.spans.push(Span {
                                text: String::new(),
                                bold: false,
                                italic: false,
                            });
                        }
                        paragraphs.push(p);
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(paragraphs)
}

pub(crate) fn export_docx(book: &Book, path: &Path) -> Result<(), String> {
    let bytes = docwrite_export::export_docx(book);
    crate::commands::write_atomically(path, &bytes)
}

fn read_limited(reader: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_IMPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err("document text exceeds the 32 MiB import limit".into());
    }
    String::from_utf8(bytes).map_err(|_| "document text is not UTF-8".into())
}

fn plain_paragraphs(text: &str) -> Vec<Paragraph> {
    text.lines()
        .map(|line| Paragraph::plain(line.trim_end_matches('\r').to_string(), false))
        .collect()
}

fn markdown_paragraphs(text: &str) -> Vec<Paragraph> {
    let mut paragraphs = Vec::new();
    let mut prose = String::new();
    let flush = |paragraphs: &mut Vec<Paragraph>, prose: &mut String| {
        if !prose.is_empty() {
            paragraphs.push(Paragraph::plain(std::mem::take(prose), false));
        }
    };
    for line in text.lines().map(|line| line.trim_end_matches('\r')) {
        if line.trim().is_empty() {
            flush(&mut paragraphs, &mut prose);
            continue;
        }
        if let Some(heading) = line.trim_start_matches('#').strip_prefix(' ')
            && line.starts_with('#')
        {
            flush(&mut paragraphs, &mut prose);
            paragraphs.push(Paragraph::plain(heading.to_string(), true));
            continue;
        }
        if !prose.is_empty() {
            prose.push(' ');
        }
        prose.push_str(line.strip_prefix("> ").unwrap_or(line));
    }
    flush(&mut paragraphs, &mut prose);
    paragraphs
}

fn package_paragraphs(path: &Path, member: &str) -> Result<Vec<Paragraph>, String> {
    let file = File::open(path).map_err(io_error)?;
    let mut archive = ZipArchive::new(file).map_err(|err| err.to_string())?;
    let xml = archive
        .by_name(member)
        .map_err(|_| format!("{} is missing {member}", path.display()))?;
    let xml = read_limited(xml)?;
    xml_paragraphs(&xml)
}

fn local_name(name: &[u8]) -> &[u8] {
    name.rsplit(|byte| *byte == b':').next().unwrap_or(name)
}

fn xml_paragraphs(xml: &str) -> Result<Vec<Paragraph>, String> {
    let mut reader = Reader::from_str(xml);
    let mut paragraphs = Vec::new();
    let mut current: Option<(String, bool)> = None;
    let push_space = |current: &mut Option<(String, bool)>| {
        if let Some((text, _)) = current {
            text.push(' ');
        }
    };
    loop {
        match reader.read_event().map_err(|err| err.to_string())? {
            Event::Start(tag) => match local_name(tag.name().as_ref()) {
                b"p" | b"h" if current.is_none() => {
                    current = Some((String::new(), local_name(tag.name().as_ref()) == b"h"));
                }
                b"tab" | b"s" if current.is_some() => push_space(&mut current),
                b"br" | b"line-break" if current.is_some() => push_space(&mut current),
                _ => {}
            },
            Event::Empty(tag) => match local_name(tag.name().as_ref()) {
                b"tab" | b"s" if current.is_some() => push_space(&mut current),
                b"br" | b"line-break" if current.is_some() => push_space(&mut current),
                _ => {}
            },
            Event::Text(text) => {
                if let Some((paragraph, _)) = &mut current {
                    let decoded = text.decode().map_err(|err| err.to_string())?;
                    paragraph.push_str(&unescape(&decoded).map_err(|err| err.to_string())?);
                }
            }
            Event::GeneralRef(reference) => {
                if let Some((paragraph, _)) = &mut current {
                    let entity =
                        format!("&{};", reference.decode().map_err(|err| err.to_string())?);
                    paragraph.push_str(&unescape(&entity).map_err(|err| err.to_string())?);
                }
            }
            Event::CData(text) => {
                if let Some((paragraph, _)) = &mut current {
                    paragraph.push_str(&text.decode().map_err(|err| err.to_string())?);
                }
            }
            Event::End(tag) if matches!(local_name(tag.name().as_ref()), b"p" | b"h") => {
                if let Some((text, heading)) = current.take() {
                    paragraphs.push(Paragraph::plain(text, heading));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(paragraphs)
}

fn io_error(err: std::io::Error) -> String {
    err.to_string()
}

fn model_error(err: docwrite_model::ModelError) -> String {
    err.to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    #[test]
    fn package_text_preserves_paragraphs_and_entities() {
        let docx = r#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>One &amp; two</w:t></w:r></w:p><w:p><w:r><w:t>Next</w:t></w:r></w:p></w:body></w:document>"#;
        let lines = xml_paragraphs(docx).unwrap();
        assert_eq!(
            lines.iter().map(|p| p.text()).collect::<Vec<_>>(),
            ["One & two", "Next"]
        );
        let odt = r#"<office:document-content xmlns:office="office" xmlns:text="text"><text:h>Heading</text:h><text:p>Body<text:s/>text</text:p></office:document-content>"#;
        let lines = xml_paragraphs(odt).unwrap();
        assert!(lines[0].heading);
        assert_eq!(lines[1].text(), "Body text");
    }

    #[test]
    fn imports_docx_and_odt_packages_as_unsaved_prose() {
        let dir = std::env::temp_dir().join(format!("docwrite-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let docx_path = dir.join("sample.docx");
        let mut source = Book::new("Sample");
        source.insert("First & second.\nAnother line.").unwrap();
        export_docx(&source, &docx_path).unwrap();
        let odt_path = dir.join("sample.odt");
        let file = File::create(&odt_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("content.xml", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(br#"<office:document-content xmlns:office="office" xmlns:text="text"><text:h>Heading</text:h><text:p>Body text.</text:p></office:document-content>"#).unwrap();
        zip.finish().unwrap();
        for (extension, path) in [("docx", docx_path), ("odt", odt_path)] {
            let editor = crate::Editor::open_document(&path).unwrap();
            assert!(editor.bundle().is_none());
            assert!(editor.is_dirty());
            let text = editor.book().plain_text();
            assert!(text.contains(if extension == "docx" {
                "First & second."
            } else {
                "Heading"
            }));
            if extension == "odt" {
                assert!(matches!(
                    editor.book().blocks().next().unwrap().kind(),
                    BlockKind::Subhead
                ));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn docx_round_trip_keeps_bold_and_italic() {
        use docwrite_model::{Mark, Position, Selection};

        let dir = std::env::temp_dir().join(format!("docwrite-styled-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut source = Book::new("Styled");
        source.insert("One bold and one italic word.").unwrap();
        let block = source.block_ids()[0];
        source
            .set_selection(Selection {
                anchor: Position::new(block, 4),
                focus: Position::new(block, 8),
            })
            .unwrap();
        source.toggle_mark(Mark::Bold).unwrap();
        source
            .set_selection(Selection {
                anchor: Position::new(block, 17),
                focus: Position::new(block, 23),
            })
            .unwrap();
        source.toggle_mark(Mark::Italic).unwrap();
        let path = dir.join("styled.docx");
        export_docx(&source, &path).unwrap();

        let editor = crate::Editor::open_document(&path).unwrap();
        let reopened = editor.book();
        // A plain document has no implicit chapter heading to import.
        assert_eq!(reopened.block_ids().len(), 1);
        let body = reopened.block(reopened.block_ids()[0]).unwrap();
        assert_eq!(body.text(), "One bold and one italic word.");
        let marks_at = |offset| {
            body.runs()
                .iter()
                .find(|run| run.start <= offset && offset < run.end)
                .map(|run| (run.marks.bold, run.marks.italic))
        };
        assert_eq!(marks_at(0), Some((false, false)));
        assert_eq!(marks_at(5), Some((true, false)), "bold survives");
        assert_eq!(marks_at(18), Some((false, true)), "italic survives");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn markdown_headings_become_subheads() {
        let dir = std::env::temp_dir().join(format!("docwrite-md-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("article.md");
        std::fs::write(&path, "# Opening\n\nA paragraph\nwrapped across lines.\n").unwrap();
        let book = import_book(&path).unwrap();
        assert_eq!(
            book.plain_text(),
            "Opening\nA paragraph wrapped across lines."
        );
        assert!(matches!(
            book.block(book.block_ids()[0]).unwrap().kind(),
            BlockKind::Subhead
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
