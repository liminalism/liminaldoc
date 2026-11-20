//! Markdown that keeps structure and drops page geometry.

use docwrite_model::{BlockKind, Book};

use crate::snapshot::{PublicationSnapshot, PublishedBlock, PublishedItem};

/// Markdown for `book`. Page size, margins and folios are not written.
///
/// ```
/// use docwrite_export::export_markdown;
/// use docwrite_model::Book;
/// let mut book = Book::new("Essay");
/// assert!(book.insert("The river.").is_ok());
/// let markdown = export_markdown(&book);
/// assert!(markdown.contains("The river."));
/// assert!(!markdown.contains("margin_inner"));
/// ```
pub fn export_markdown(book: &Book) -> String {
    let snapshot = PublicationSnapshot::from_book(book);
    export_markdown_snapshot(&snapshot)
}

/// Render a [`PublicationSnapshot`] as semantic Markdown.
pub fn export_markdown_snapshot(snapshot: &PublicationSnapshot) -> String {
    let mut out = String::new();
    let mut notes = Vec::new();
    for chapter in &snapshot.chapters {
        for item in chapter.items() {
            match item {
                PublishedItem::Block(block) => {
                    match &block.kind {
                        BlockKind::ChapterTitle | BlockKind::Subhead => {
                            out.push_str("# ");
                            out.push_str(&inline(&block));
                            push_note(&block, &mut notes, &mut out);
                            out.push_str("\n\n");
                        }
                        BlockKind::BlockQuote | BlockKind::Epigraph => {
                            out.push_str("> ");
                            out.push_str(&inline(&block));
                            push_note(&block, &mut notes, &mut out);
                            out.push_str("\n\n");
                        }
                        BlockKind::Image { asset } => {
                            let target = asset
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .map_or_else(
                                    || "assets/image".to_string(),
                                    |p| {
                                        if p.starts_with("assets/") {
                                            p.to_string()
                                        } else {
                                            format!("assets/{p}")
                                        }
                                    },
                                );
                            out.push_str("![");
                            out.push_str(&block.text);
                            out.push_str("](");
                            out.push_str(&target);
                            out.push(')');
                            push_note(&block, &mut notes, &mut out);
                            out.push_str("\n\n");
                        }
                        BlockKind::SceneBreak => {
                            if block.text.trim().is_empty() {
                                out.push_str("* * *\n\n");
                            } else {
                                out.push_str(&inline(&block));
                                out.push_str("\n\n");
                            }
                        }
                        _ => {
                            if block.text.is_empty() && block.note.is_none() {
                                continue;
                            }
                            out.push_str(&inline(&block));
                            push_note(&block, &mut notes, &mut out);
                            out.push_str("\n\n");
                        }
                    }
                }
                PublishedItem::Table(table) => {
                    let cols = table.columns.max(1);
                    for (r_idx, row) in table.rows.iter().enumerate() {
                        out.push('|');
                        for c_idx in 0..cols {
                            let cell_text = row
                                .iter()
                                .find(|cell| cell.column == c_idx)
                                .map(|cell| {
                                    cell.paragraphs
                                        .iter()
                                        .map(inline)
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                })
                                .unwrap_or_default();
                            out.push(' ');
                            out.push_str(&cell_text.replace('|', "\\|"));
                            out.push_str(" |");
                        }
                        out.push('\n');
                        if r_idx == 0 {
                            out.push('|');
                            for _ in 0..cols {
                                out.push_str(" --- |");
                            }
                            out.push('\n');
                        }
                    }
                    out.push('\n');
                }
            }
        }
    }
    for note in notes {
        out.push_str(&note);
    }
    out
}

fn push_note(block: &PublishedBlock, notes: &mut Vec<String>, out: &mut String) {
    if let Some(note) = &block.note {
        let num = note.number;
        let text = &note.text;
        out.push_str(&format!("[^{num}]"));
        notes.push(format!("[^{num}]: {text}\n"));
    }
}

/// A block's text with each run's emphasis and link, run by run.
fn inline(block: &PublishedBlock) -> String {
    if block.runs.is_empty() {
        return block.text.clone();
    }
    let chars: Vec<char> = block.text.chars().collect();
    let mut out = String::new();
    for run in &block.runs {
        let piece: String = chars
            .get(run.start..run.end.min(chars.len()))
            .unwrap_or(&[])
            .iter()
            .collect();
        if piece.trim().is_empty() {
            out.push_str(&piece);
            continue;
        }
        // Markers hug the words: spaces at a run's edges stay outside them.
        let lead = piece.len() - piece.trim_start().len();
        let trail = piece.len() - piece.trim_end().len();
        let core = piece.trim();
        let mut text = core.to_string();
        if run.marks.italic {
            text = format!("*{text}*");
        }
        if run.marks.bold {
            text = format!("**{text}**");
        }
        if let Some(link) = &run.marks.link {
            text = format!("[{text}]({link})");
        }
        out.push_str(&piece[..lead]);
        out.push_str(&text);
        out.push_str(&piece[piece.len() - trail..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::export_markdown;
    use docwrite_model::Book;

    #[test]
    fn emphasis_and_links_cover_only_their_own_words() {
        use docwrite_model::{Mark, Position, RunMarks, Selection};
        let mut book = Book::new("Marks");
        assert!(book.insert("A plain sentence with one bold word.").is_ok());
        let block = book.block_ids()[0];
        assert!(
            book.set_selection(Selection {
                anchor: Position::new(block, 26),
                focus: Position::new(block, 30),
            })
            .is_ok()
        );
        assert!(book.toggle_mark(Mark::Bold).is_ok());
        assert!(
            book.set_selection(Selection::collapsed(Position::new(block, 36)))
                .is_ok()
        );
        let link = RunMarks {
            link: Some("https://example.test".into()),
            ..RunMarks::default()
        };
        assert!(book.insert_with_marks(" See this.", link).is_ok());
        let markdown = export_markdown(&book);
        assert!(
            markdown.contains(
                "A plain sentence with one **bold** word. [See this.](https://example.test)"
            ),
            "{markdown}"
        );
    }

    #[test]
    fn markdown_keeps_the_sentence_and_drops_page_geometry() {
        let mut book = Book::new("Essay");
        assert!(book.insert("The river.").is_ok());
        let markdown = export_markdown(&book);
        assert!(markdown.contains("The river."), "{markdown}");
        assert!(!markdown.contains("margin_inner"), "{markdown}");
        assert!(!markdown.contains("width_pt"), "{markdown}");
    }
}
