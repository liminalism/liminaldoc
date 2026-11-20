//! Native Typst project export (`manuscript.typ`, `template.typ`, `chapters/*.typ`, `references.bib`).
//!
//! Serializes a [`PublicationSnapshot`] into a ready-to-compile Typst book
//! project directory while recording block-to-source mappings ([`SourceAnchor`])
//! for selective proof-to-source navigation.

use std::collections::BTreeMap;
use std::path::Path;

use docwrite_model::{Align, BlockId, BlockKind, Book, ChapterStart, Script};

use crate::snapshot::{
    PublicationSnapshot, PublishedBlock, PublishedChapter, PublishedItem, PublishedTable,
    SemanticStyle, SourceAnchor, sanitize_bib_key,
};

/// An exported multi-file Typst project and its block-to-source anchor map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypstProject {
    /// Project-relative file paths (`"manuscript.typ"`, `"template.typ"`, `"chapters/..."`) and contents.
    pub files: BTreeMap<String, String>,
    /// Bundle-relative image asset paths referenced by the manuscript.
    pub assets: Vec<String>,
    /// Forward map from manuscript [`BlockId`] to generated `.typ` file and line number.
    pub block_anchors: BTreeMap<BlockId, SourceAnchor>,
}

impl TypstProject {
    /// Resolve a generated `.typ` file and 1-based line number back to the manuscript [`BlockId`].
    pub fn block_at(&self, file: &str, line: usize) -> Option<BlockId> {
        self.block_anchors
            .iter()
            .filter(|(_, anchor)| anchor.file == file && anchor.line <= line)
            .max_by_key(|(_, anchor)| anchor.line)
            .map(|(id, _)| *id)
    }

    /// Write the complete Typst project directory to `dir`, copying any referenced
    /// bundle assets from `bundle_root` into `dir/images/`.
    pub fn write_to_dir(&self, dir: &Path, bundle_root: Option<&Path>) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(dir.join("chapters")).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(dir.join("images")).map_err(|e| e.to_string())?;

        for (rel_path, content) in &self.files {
            let full = dir.join(rel_path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&full, content.as_bytes()).map_err(|e| e.to_string())?;
        }

        if let Some(root) = bundle_root {
            for asset in &self.assets {
                let file_name = Path::new(asset)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| asset.clone());
                let candidates = [root.join(asset), root.join("assets").join(&file_name)];
                if let Some(src) = candidates.iter().find(|p| p.is_file()) {
                    let dst = dir.join("images").join(&file_name);
                    let _ = std::fs::copy(src, dst);
                }
            }
        }
        Ok(())
    }
}

/// Build a [`TypstProject`] from `book`.
pub fn export_typst_project(book: &Book) -> TypstProject {
    let snapshot = PublicationSnapshot::from_book(book);
    export_typst_snapshot(&snapshot)
}

/// Build a [`TypstProject`] from an already-normalized [`PublicationSnapshot`].
pub fn export_typst_snapshot(snapshot: &PublicationSnapshot) -> TypstProject {
    let mut files = BTreeMap::new();
    let mut block_anchors = BTreeMap::new();

    files.insert("template.typ".into(), build_template_typ(snapshot));
    files.insert("manuscript.typ".into(), build_manuscript_typ(snapshot));

    for chapter in &snapshot.chapters {
        let rel_path = format!("chapters/{}.typ", chapter.file_stem);
        let content = build_chapter_typ(chapter, &rel_path, &mut block_anchors);
        files.insert(rel_path, content);
    }

    if !snapshot.bibliography.is_empty() {
        files.insert("references.bib".into(), snapshot.to_bibtex());
    }

    TypstProject {
        files,
        assets: snapshot.assets.clone(),
        block_anchors,
    }
}

fn build_template_typ(snapshot: &PublicationSnapshot) -> String {
    let m = &snapshot.primary_master;
    let body = snapshot.style("Body");
    let leading_gap = (body.leading_pt - body.size_pt).max(2.0);
    format!(
        r#"// LiminalDoc Typst book template.
#let book(
  title: "Untitled",
  width: {w}pt,
  height: {h}pt,
  margin-top: {top}pt,
  margin-bottom: {bottom}pt,
  margin-inner: {inner}pt,
  margin-outer: {outer}pt,
  body-size: {size}pt,
  leading: {lead}pt,
  first-indent: {indent}pt,
  contents: false,
  body,
) = {{
  set document(title: title)
  set page(
    width: width,
    height: height,
    margin: (
      top: margin-top,
      bottom: margin-bottom,
      inside: margin-inner,
      outside: margin-outer,
    ),
    numbering: {numbering},
  )
  set text(size: body-size)
  set par(leading: leading, first-line-indent: first-indent, justify: true)

  if contents {{
    outline(indent: auto)
    pagebreak(weak: true)
  }}

  body
}}

#let first-par(body) = {{
  set par(first-line-indent: 0pt)
  body
}}

#let block-quote(body) = pad(left: 24pt, right: 24pt, y: 6pt, body)

#let epigraph(body) = pad(left: 72pt, right: 18pt, y: 8pt, emph(body))

#let verse(body) = pad(left: 24pt, y: 6pt, body)

#let scene-break(body) = align(center, pad(y: 12pt, if body == [] [* \* \* \* *] else {{ body }}))

#let chapter-mark(title) = metadata(title)
"#,
        w = m.width_pt,
        h = m.height_pt,
        top = m.margin_top,
        bottom = m.margin_bottom,
        inner = m.margin_inner,
        outer = m.margin_outer,
        size = body.size_pt,
        lead = leading_gap,
        indent = body.first_indent_pt.max(0.0),
        numbering = if m.folio { "\"1\"" } else { "none" },
    )
}

fn build_manuscript_typ(snapshot: &PublicationSnapshot) -> String {
    let m = &snapshot.primary_master;
    let body = snapshot.style("Body");
    let leading_gap = (body.leading_pt - body.size_pt).max(2.0);
    let mut out = format!(
        r#"#import "template.typ": *

#show: book.with(
  title: "{title}",
  width: {w}pt,
  height: {h}pt,
  margin-top: {top}pt,
  margin-bottom: {bottom}pt,
  margin-inner: {inner}pt,
  margin-outer: {outer}pt,
  body-size: {size}pt,
  leading: {lead}pt,
  first-indent: {indent}pt,
  contents: {contents},
)

"#,
        title = typst_string_escape(&snapshot.title),
        w = m.width_pt,
        h = m.height_pt,
        top = m.margin_top,
        bottom = m.margin_bottom,
        inner = m.margin_inner,
        outer = m.margin_outer,
        size = body.size_pt,
        lead = leading_gap,
        indent = body.first_indent_pt.max(0.0),
        contents = snapshot.has_contents,
    );

    for chapter in &snapshot.chapters {
        if chapter.starts_part && !chapter.part_title.is_empty() {
            out.push_str(&format!(
                "// Part: {}\n= {}\n\n",
                chapter.part_title,
                typst_inline_escape(&chapter.part_title)
            ));
        }
        out.push_str(&format!("#include \"chapters/{}.typ\"\n", chapter.file_stem));
    }

    if !snapshot.bibliography.is_empty() {
        out.push_str("\n#bibliography(\"references.bib\")\n");
    }

    out
}

fn build_chapter_typ(
    chapter: &PublishedChapter,
    rel_path: &str,
    block_anchors: &mut BTreeMap<BlockId, SourceAnchor>,
) -> String {
    let mut out = String::new();
    let mut current_line = 1usize;

    let push_line = |out: &mut String, current_line: &mut usize, line: &str| {
        out.push_str(line);
        out.push('\n');
        *current_line += line.chars().filter(|&c| c == '\n').count() + 1;
    };

    if chapter.number > 1 {
        match chapter.template.start {
            ChapterStart::NextRecto => push_line(
                &mut out,
                &mut current_line,
                "#pagebreak(weak: true, to: \"odd\")",
            ),
            ChapterStart::NextPage => {
                push_line(&mut out, &mut current_line, "#pagebreak(weak: true)")
            }
        }
        push_line(&mut out, &mut current_line, "");
    }

    let starts_with_title = chapter
        .blocks
        .first()
        .is_some_and(|b| b.semantic_style == SemanticStyle::ChapterTitle);
    if !chapter.title.is_empty() && !starts_with_title {
        push_line(
            &mut out,
            &mut current_line,
            &format!("#chapter-mark(\"{}\")", typst_string_escape(&chapter.title)),
        );
        push_line(&mut out, &mut current_line, "");
    }

    for item in chapter.items() {
        match item {
            PublishedItem::Block(block) => {
                if block.text.is_empty()
                    && block.note.is_none()
                    && !matches!(block.kind, BlockKind::SceneBreak | BlockKind::Image { .. })
                {
                    continue;
                }
                if let Some(id) = block.id {
                    let anchor_name = format!("block-{}", id.raw());
                    push_line(
                        &mut out,
                        &mut current_line,
                        &format!("// liminaldoc:block:{}", id.raw()),
                    );
                    block_anchors.insert(
                        id,
                        SourceAnchor {
                            file: rel_path.to_string(),
                            line: current_line,
                            anchor: anchor_name,
                        },
                    );
                }
                let rendered = render_typst_block(&block);
                push_line(&mut out, &mut current_line, &rendered);
                push_line(&mut out, &mut current_line, "");
            }
            PublishedItem::Table(table) => {
                if let Some(first_id) = table
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .and_then(|c| c.paragraphs.first())
                    .and_then(|p| p.id)
                {
                    let anchor_name = format!("block-{}", first_id.raw());
                    push_line(
                        &mut out,
                        &mut current_line,
                        &format!("// liminaldoc:block:{}", first_id.raw()),
                    );
                    block_anchors.insert(
                        first_id,
                        SourceAnchor {
                            file: rel_path.to_string(),
                            line: current_line,
                            anchor: anchor_name,
                        },
                    );
                }
                let rendered = render_typst_table(&table);
                push_line(&mut out, &mut current_line, &rendered);
                push_line(&mut out, &mut current_line, "");
            }
        }
    }

    out
}

fn render_typst_block(block: &PublishedBlock) -> String {
    let mut inline = render_typst_inline(block);
    if let Some(note) = &block.note {
        inline.push_str(&format!(
            "#footnote[{}]",
            typst_inline_escape(&note.text)
        ));
    }
    for term in &block.index_entries {
        inline.push_str(&format!(" /* index: {} */", term.replace("*/", "")));
    }

    let label = block
        .id
        .map(|id| format!(" <block-{}>", id.raw()))
        .unwrap_or_default();

    let body = match &block.kind {
        BlockKind::ChapterTitle => format!("= {inline}{label}"),
        BlockKind::Subhead => format!("== {inline}{label}"),
        BlockKind::BlockQuote => format!("#block-quote[{inline}]"),
        BlockKind::Epigraph => format!("#epigraph[{inline}]"),
        BlockKind::Verse => format!("#verse[{}]", inline.replace('\n', "\\\n")),
        BlockKind::SceneBreak => {
            if inline.trim().is_empty() {
                "#scene-break[]".to_string()
            } else {
                format!("#scene-break[{inline}]")
            }
        }
        BlockKind::Image { asset } => {
            let file_name = asset
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .and_then(|p| Path::new(p).file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image.png".into());
            if inline.trim().is_empty() {
                format!(
                    "#figure(image(\"../images/{}\")){label}",
                    typst_string_escape(&file_name)
                )
            } else {
                format!(
                    "#figure(image(\"../images/{}\"), caption: [{inline}]){label}",
                    typst_string_escape(&file_name)
                )
            }
        }
        BlockKind::Caption => format!("#align(center)[{inline}]"),
        BlockKind::BibliographyEntry => format!("#par(hanging-indent: 18pt)[{inline}]"),
        BlockKind::Body | BlockKind::TableCell { .. } => {
            if block.semantic_style == SemanticStyle::FirstParagraph {
                format!("#first-par[{inline}]")
            } else {
                inline
            }
        }
    };

    if let Some(align) = block.align {
        match align {
            Align::Center => format!("#align(center)[{body}]"),
            Align::Right => format!("#align(right)[{body}]"),
            Align::Left | Align::Justify => body,
        }
    } else {
        body
    }
}

fn render_typst_table(table: &PublishedTable) -> String {
    let cols = table.columns.max(1);
    let mut out = format!("#table(\n  columns: {cols},\n");
    for row in &table.rows {
        for cell in row {
            let cell_text = cell
                .paragraphs
                .iter()
                .map(render_typst_inline)
                .collect::<Vec<_>>()
                .join("\n\n");
            if cell.col_span > 1 || cell.row_span > 1 {
                out.push_str(&format!(
                    "  table.cell(colspan: {}, rowspan: {})[{}],\n",
                    cell.col_span, cell.row_span, cell_text
                ));
            } else {
                out.push_str(&format!("  [{cell_text}],\n"));
            }
        }
    }
    out.push(')');
    out
}

fn render_typst_inline(block: &PublishedBlock) -> String {
    if block.runs.is_empty() {
        return typst_inline_escape(&block.text);
    }
    let chars: Vec<char> = block.text.chars().collect();
    let mut out = String::new();
    for run in &block.runs {
        let piece: String = chars
            .get(run.start..run.end.min(chars.len()))
            .unwrap_or(&[])
            .iter()
            .collect();
        if piece.is_empty() {
            continue;
        }
        if let Some(cite_key) = &run.marks.citation {
            let key = sanitize_bib_key(cite_key);
            out.push_str(&format!("#cite(<{key}>)"));
            continue;
        }
        if piece.trim().is_empty() {
            out.push_str(&piece);
            continue;
        }
        let lead = piece.len() - piece.trim_start().len();
        let trail = piece.len() - piece.trim_end().len();
        let core = typst_inline_escape(piece.trim());
        let mut formatted = core;
        if run.marks.small_caps {
            formatted = format!("#smallcaps[{formatted}]");
        }
        match run.marks.script {
            Script::Normal => {}
            Script::Super => formatted = format!("#super[{formatted}]"),
            Script::Sub => formatted = format!("#sub[{formatted}]"),
        }
        if run.marks.italic {
            formatted = format!("_{formatted}_");
        }
        if run.marks.bold {
            formatted = format!("*{formatted}*");
        }
        if let Some(link) = &run.marks.link
            && !link.is_empty()
        {
            formatted = format!(
                "#link(\"{}\")[{formatted}]",
                typst_string_escape(link)
            );
        }
        out.push_str(&piece[..lead]);
        out.push_str(&formatted);
        out.push_str(&piece[piece.len() - trail..]);
    }
    out
}

fn typst_string_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn typst_inline_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' | '#' | '*' | '_' | '[' | ']' | '$' | '<' | '>' | '@' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}
