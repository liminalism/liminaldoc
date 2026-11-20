//! LaTeX / Tectonic project export (`manuscript.tex`, `liminaldoc.sty`, `chapters/*.tex`, `references.bib`).
//!
//! Serializes a [`PublicationSnapshot`] into a standalone, editable LaTeX book
//! project directory while recording block-to-source mappings ([`SourceAnchor`])
//! for selective proof-to-source navigation.

use std::collections::BTreeMap;
use std::path::Path;

use docwrite_model::{Align, BlockId, BlockKind, Book, ChapterStart, Script};

use crate::snapshot::{
    PublicationSnapshot, PublishedBlock, PublishedChapter, PublishedItem, PublishedTable,
    SemanticStyle, SourceAnchor, sanitize_bib_key,
};

/// An exported multi-file LaTeX project and its block-to-source anchor map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatexProject {
    /// Project-relative file paths (`"manuscript.tex"`, `"liminaldoc.sty"`, `"chapters/..."`) and contents.
    pub files: BTreeMap<String, String>,
    /// Bundle-relative image asset paths referenced by the manuscript.
    pub assets: Vec<String>,
    /// Forward map from manuscript [`BlockId`] to generated `.tex` file and line number.
    pub block_anchors: BTreeMap<BlockId, SourceAnchor>,
}

impl LatexProject {
    /// Resolve a generated `.tex` file and 1-based line number back to the manuscript [`BlockId`].
    pub fn block_at(&self, file: &str, line: usize) -> Option<BlockId> {
        self.block_anchors
            .iter()
            .filter(|(_, anchor)| anchor.file == file && anchor.line <= line)
            .max_by_key(|(_, anchor)| anchor.line)
            .map(|(id, _)| *id)
    }

    /// Write the complete LaTeX project directory to `dir`, copying any referenced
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

/// Build a [`LatexProject`] from `book`.
pub fn export_latex_project(book: &Book) -> LatexProject {
    let snapshot = PublicationSnapshot::from_book(book);
    export_latex_snapshot(&snapshot)
}

/// Build a [`LatexProject`] from an already-normalized [`PublicationSnapshot`].
pub fn export_latex_snapshot(snapshot: &PublicationSnapshot) -> LatexProject {
    let mut files = BTreeMap::new();
    let mut block_anchors = BTreeMap::new();

    files.insert("liminaldoc.sty".into(), build_liminaldoc_sty(snapshot));
    files.insert("manuscript.tex".into(), build_manuscript_tex(snapshot));

    for chapter in &snapshot.chapters {
        let rel_path = format!("chapters/{}.tex", chapter.file_stem);
        let content = build_chapter_tex(chapter, &rel_path, &mut block_anchors);
        files.insert(rel_path, content);
    }

    if !snapshot.bibliography.is_empty() {
        files.insert("references.bib".into(), snapshot.to_bibtex());
    }

    LatexProject {
        files,
        assets: snapshot.assets.clone(),
        block_anchors,
    }
}

fn build_liminaldoc_sty(snapshot: &PublicationSnapshot) -> String {
    let m = &snapshot.primary_master;
    let body = snapshot.style("Body");
    let index_setup = if snapshot.index_terms.is_empty() {
        ""
    } else {
        "\\RequirePackage{makeidx}\n\\makeindex\n"
    };
    format!(
        r#"% LiminalDoc book publication style package.
\NeedsTeXFormat{{LaTeX2e}}
\ProvidesPackage{{liminaldoc}}[2026/11/14 LiminalDoc Book Typography]

\RequirePackage{{graphicx}}
\RequirePackage[hidelinks]{{hyperref}}
{index_setup}
% Page geometry from primary PageMaster ({master_name})
\setstocksize{{{h}pt}}{{{w}pt}}
\settrimmedsize{{{h}pt}}{{{w}pt}}{{*}}
\setlrmarginsandblock{{{inner}pt}}{{{outer}pt}}{{*}}
\setulmarginsandblock{{{top}pt}}{{{bottom}pt}}{{*}}
\checkandfixthelayout

\setlength{{\parindent}}{{{indent}pt}}

% Semantic environments and commands
\newcommand{{\liminalfirstpar}}[1]{{\noindent #1}}
\newenvironment{{liminalepigraph}}{{\begin{{quote}}\itshape}}{{\end{{quote}}}}
\newcommand{{\liminalscenebreak}}[1]{{\par\bigskip\noindent\centerline{{#1}}\bigskip\par}}
\newcommand{{\liminalblock}}[1]{{\hypertarget{{block:#1}}{{}}}}
"#,
        index_setup = index_setup,
        master_name = latex_escape(&m.name),
        w = m.width_pt,
        h = m.height_pt,
        top = m.margin_top,
        bottom = m.margin_bottom,
        inner = m.margin_inner,
        outer = m.margin_outer,
        indent = body.first_indent_pt.max(0.0),
    )
}

fn build_manuscript_tex(snapshot: &PublicationSnapshot) -> String {
    let open_mode = match snapshot
        .chapters
        .first()
        .map(|c| c.template.start)
        .unwrap_or(ChapterStart::NextRecto)
    {
        ChapterStart::NextRecto => "openright",
        ChapterStart::NextPage => "openany",
    };
    let mut out = format!(
        r#"\documentclass[11pt,twoside,{open_mode}]{{memoir}}
\usepackage{{liminaldoc}}

\title{{{title}}}

\begin{{document}}
\frontmatter
"#,
        open_mode = open_mode,
        title = latex_escape(&snapshot.title),
    );

    if snapshot.has_contents {
        out.push_str("\\tableofcontents*\n");
    }

    out.push_str("\n\\mainmatter\n");
    for chapter in &snapshot.chapters {
        if chapter.starts_part && !chapter.part_title.is_empty() {
            out.push_str(&format!("\\part{{{}}}\n", latex_escape(&chapter.part_title)));
        }
        out.push_str(&format!("\\include{{chapters/{}}}\n", chapter.file_stem));
    }

    if !snapshot.bibliography.is_empty() || !snapshot.index_terms.is_empty() {
        out.push_str("\n\\backmatter\n");
        if !snapshot.bibliography.is_empty() {
            out.push_str("\\bibliographystyle{plain}\n\\bibliography{references}\n");
        }
        if !snapshot.index_terms.is_empty() {
            out.push_str("\\printindex\n");
        }
    }

    out.push_str("\n\\end{document}\n");
    out
}

fn build_chapter_tex(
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

    push_line(
        &mut out,
        &mut current_line,
        &format!(
            "% Chapter {}: {}",
            chapter.number,
            chapter.title.replace('\n', " ")
        ),
    );

    let starts_with_title = chapter
        .blocks
        .first()
        .is_some_and(|b| b.semantic_style == SemanticStyle::ChapterTitle);
    if !chapter.title.is_empty() && !starts_with_title {
        push_line(
            &mut out,
            &mut current_line,
            &format!("\\chaptermark{{{}}}", latex_escape(&chapter.title)),
        );
    }
    push_line(&mut out, &mut current_line, "");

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
                        &format!("% liminaldoc:block:{}\n\\liminalblock{{{}}}", id.raw(), id.raw()),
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
                let rendered = render_latex_block(&block);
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
                        &format!(
                            "% liminaldoc:block:{}\n\\liminalblock{{{}}}",
                            first_id.raw(),
                            first_id.raw()
                        ),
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
                let rendered = render_latex_table(&table);
                push_line(&mut out, &mut current_line, &rendered);
                push_line(&mut out, &mut current_line, "");
            }
        }
    }

    out
}

fn render_latex_block(block: &PublishedBlock) -> String {
    let mut inline = render_latex_inline(block);
    if let Some(note) = &block.note {
        inline.push_str(&format!("\\footnote{{{}}}", latex_escape(&note.text)));
    }
    for term in &block.index_entries {
        inline.push_str(&format!("\\index{{{}}}", latex_escape(term)));
    }

    let body = match &block.kind {
        BlockKind::ChapterTitle => format!("\\chapter{{{inline}}}"),
        BlockKind::Subhead => format!("\\section{{{inline}}}"),
        BlockKind::BlockQuote => format!("\\begin{{quote}}\n{inline}\n\\end{{quote}}"),
        BlockKind::Epigraph => {
            format!("\\begin{{liminalepigraph}}\n{inline}\n\\end{{liminalepigraph}}")
        }
        BlockKind::Verse => {
            let lines = inline.replace('\n', " \\\\\n");
            format!("\\begin{{verse}}\n{lines}\n\\end{{verse}}")
        }
        BlockKind::SceneBreak => {
            if inline.trim().is_empty() {
                "\\liminalscenebreak{* * *}".to_string()
            } else {
                format!("\\liminalscenebreak{{{inline}}}")
            }
        }
        BlockKind::Image { asset } => {
            let file_name = asset
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .and_then(|p| Path::new(p).file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image".into());
            let mut fig = format!(
                "\\begin{{figure}}[htbp]\n\\centering\n\\includegraphics[width=0.8\\textwidth]{{images/{}}}\n",
                latex_escape(&file_name)
            );
            if !inline.trim().is_empty() {
                fig.push_str(&format!("\\caption{{{inline}}}\n"));
            }
            fig.push_str("\\end{figure}");
            fig
        }
        BlockKind::Caption => format!("\\begin{{center}}\n{inline}\n\\end{{center}}"),
        BlockKind::BibliographyEntry => {
            format!("\\noindent\\hangindent=1.5em {inline}")
        }
        BlockKind::Body | BlockKind::TableCell { .. } => {
            if block.semantic_style == SemanticStyle::FirstParagraph {
                format!("\\liminalfirstpar{{{inline}}}")
            } else {
                inline
            }
        }
    };

    if let Some(align) = block.align {
        match align {
            Align::Center => format!("\\begin{{center}}\n{body}\n\\end{{center}}"),
            Align::Right => format!("\\begin{{flushright}}\n{body}\n\\end{{flushright}}"),
            Align::Left | Align::Justify => body,
        }
    } else {
        body
    }
}

fn render_latex_table(table: &PublishedTable) -> String {
    let cols = table.columns.max(1);
    let spec = "l".repeat(cols);
    let mut out = format!("\\begin{{tabular}}{{{spec}}}\n\\hline\n");
    for row in &table.rows {
        let mut cells = Vec::with_capacity(row.len());
        for cell in row {
            let text = cell
                .paragraphs
                .iter()
                .map(render_latex_inline)
                .collect::<Vec<_>>()
                .join(" ");
            if cell.col_span > 1 {
                cells.push(format!("\\multicolumn{{{}}}{{l}}{{{text}}}", cell.col_span));
            } else {
                cells.push(text);
            }
        }
        out.push_str(&cells.join(" & "));
        out.push_str(" \\\\\n");
    }
    out.push_str("\\hline\n\\end{tabular}");
    out
}

fn render_latex_inline(block: &PublishedBlock) -> String {
    if block.runs.is_empty() {
        return latex_escape(&block.text);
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
            out.push_str(&format!("\\cite{{{key}}}"));
            continue;
        }
        if piece.trim().is_empty() {
            out.push_str(&latex_escape(&piece));
            continue;
        }
        let lead = piece.len() - piece.trim_start().len();
        let trail = piece.len() - piece.trim_end().len();
        let core = latex_escape(piece.trim());
        let mut formatted = core;
        if run.marks.small_caps {
            formatted = format!("\\textsc{{{formatted}}}");
        }
        match run.marks.script {
            Script::Normal => {}
            Script::Super => formatted = format!("\\textsuperscript{{{formatted}}}"),
            Script::Sub => formatted = format!("\\textsubscript{{{formatted}}}"),
        }
        if run.marks.italic {
            formatted = format!("\\textit{{{formatted}}}");
        }
        if run.marks.bold {
            formatted = format!("\\textbf{{{formatted}}}");
        }
        if let Some(link) = &run.marks.link
            && !link.is_empty()
        {
            formatted = format!("\\href{{{}}}{{{formatted}}}", latex_url_escape(link));
        }
        out.push_str(&latex_escape(&piece[..lead]));
        out.push_str(&formatted);
        out.push_str(&latex_escape(&piece[piece.len() - trail..]));
    }
    out
}

/// Escape special LaTeX characters in prose text.
pub fn latex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\textbackslash{}"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '&' => out.push_str("\\&"),
            '%' => out.push_str("\\%"),
            '$' => out.push_str("\\$"),
            '#' => out.push_str("\\#"),
            '_' => out.push_str("\\_"),
            '~' => out.push_str("\\textasciitilde{}"),
            '^' => out.push_str("\\textasciicircum{}"),
            _ => out.push(ch),
        }
    }
    out
}

fn latex_url_escape(url: &str) -> String {
    url.replace('%', "\\%").replace('#', "\\#")
}
