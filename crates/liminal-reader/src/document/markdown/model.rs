//! Markdown block model, parsed from a CommonMark event stream.
//!
//! A port of `MarkdownViewer.Wpf`'s `MarkdownDocumentService` block walk onto
//! pulldown-cmark events. The WPF viewer walks a Markdig AST and converts each
//! block (`ConvertBlock`) and inline (`AppendInline`); this module walks the
//! equivalent event stream and converts each container the same way: headings,
//! paragraphs, quotes, ordered and unordered lists with nesting, fenced and
//! indented code blocks, pipe tables with column alignment, thematic breaks,
//! HTML blocks rendered as muted monospace, and the full inline set
//! (emphasis, strong, strikethrough, code spans, links, images, task-list
//! markers, autolinks, inline HTML). One addition the WPF viewer lacked: a
//! `carousel` fence, as AI agents write them, is read as its Markdown slides.
//!
//! Soft line breaks inside prose collapse to spaces so hard-wrapped CommonMark
//! paragraphs and list items reflow smoothly across the fixed page measure,
//! while explicit hard breaks (two trailing spaces, a trailing backslash, or
//! inline `<br>` tags) force a line break. Images keep their URL and alt text;
//! the URL is decoded by `images` and the alt text is the fallback.

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag,
};

/// The CommonMark extensions this port enables, matching the WPF viewer's
/// advanced pipeline (tables, footnotes, strikethrough, task lists) plus GFM
/// alerts, definition lists, heading attributes, YAML front
/// matter (parsed and then skipped, never rendered), and math spans (rendered
/// as code).
pub fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_HEADING_ATTRIBUTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_DEFINITION_LIST
}

/// One block of a parsed Markdown document.
#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    /// A `#`–`######` heading; `level` is clamped to 1–6.
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Block>>,
    },
    Code {
        language: Option<String>,
        text: String,
    },
    Table {
        alignments: Vec<TableAlign>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
    /// Raw HTML, rendered as muted monospace like the WPF viewer.
    Html(String),
}

/// One inline element inside a block.
#[derive(Debug, Clone, PartialEq)]
pub enum Inline {
    Text(String),
    /// An explicit hard line break (`  \n`, `\\\n`, or `<br>`).
    Break,
    Code(String),
    /// Single `*`/`_` emphasis (italic).
    Emphasis(Vec<Inline>),
    /// Double `**`/`__` emphasis (bold).
    Strong(Vec<Inline>),
    /// `~~` strikethrough.
    Strike(Vec<Inline>),
    Link {
        url: String,
        title: String,
        children: Vec<Inline>,
    },
    /// A local image that decodes is drawn (see `images`); otherwise `alt`
    /// renders in its place.
    Image {
        url: String,
        alt: String,
    },
    Task(bool),
    Html(String),
}

/// A pipe-table column alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

impl TableAlign {
    fn from_pulldown(alignment: Alignment) -> Self {
        match alignment {
            Alignment::Center => Self::Center,
            Alignment::Right => Self::Right,
            Alignment::Left | Alignment::None => Self::Left,
        }
    }
}

/// Parse Markdown source into blocks.
pub fn parse_markdown(text: &str) -> Vec<Block> {
    let parser = Parser::new_ext(text, markdown_options());
    let mut events = parser.peekable();
    parse_blocks(&mut events)
}

type EventStream<'a> = std::iter::Peekable<Parser<'a>>;

fn is_inline_tag(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Link { .. }
            | Tag::Image { .. }
            | Tag::Superscript
            | Tag::Subscript
    )
}

fn parse_blocks(events: &mut EventStream<'_>) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut stray: Vec<Inline> = Vec::new();
    while events.peek().is_some() {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Start(_)) => {
                let Some(Event::Start(tag)) = events.next() else {
                    break;
                };
                if is_inline_tag(&tag) {
                    // Tight list items emit inline containers directly inside
                    // `Tag::Item` without an enclosing `Tag::Paragraph`; keep
                    // them in the active inline stream so the item stays one
                    // paragraph and retains its bold/italic/link spans.
                    push_container_inline(&mut stray, tag, events);
                } else {
                    flush_stray(&mut blocks, &mut stray);
                    blocks.extend(parse_container(tag, events));
                }
            }
            Some(Event::Rule) => {
                events.next();
                flush_stray(&mut blocks, &mut stray);
                blocks.push(Block::Rule);
            }
            Some(_) => {
                let Some(event) = events.next() else {
                    break;
                };
                push_single_inline(&mut stray, event);
            }
        }
    }
    flush_stray(&mut blocks, &mut stray);
    blocks
}

fn flush_stray(blocks: &mut Vec<Block>, stray: &mut Vec<Inline>) {
    if !stray.is_empty() {
        blocks.push(Block::Paragraph(std::mem::take(stray)));
    }
}

fn quote_kind_label(kind: BlockQuoteKind) -> &'static str {
    match kind {
        BlockQuoteKind::Note => "Note",
        BlockQuoteKind::Tip => "Tip",
        BlockQuoteKind::Important => "Important",
        BlockQuoteKind::Warning => "Warning",
        BlockQuoteKind::Caution => "Caution",
    }
}

fn is_html_comment(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("<!--") && trimmed.ends_with("-->")
}

fn is_html_break(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("<br>")
        || trimmed.eq_ignore_ascii_case("<br/>")
        || trimmed.eq_ignore_ascii_case("<br />")
}

/// Convert one container start tag plus its contents.
fn parse_container(tag: Tag<'_>, events: &mut EventStream<'_>) -> Vec<Block> {
    match tag {
        Tag::Paragraph => vec![Block::Paragraph(parse_inlines(events))],
        Tag::Heading { level, .. } => vec![Block::Heading {
            level: heading_level(level),
            inlines: parse_inlines(events),
        }],
        Tag::BlockQuote(kind) => {
            let mut inner = parse_inner_blocks(events);
            if let Some(kind) = kind {
                let label = quote_kind_label(kind);
                inner.insert(
                    0,
                    Block::Paragraph(vec![Inline::Strong(vec![Inline::Text(label.to_owned())])]),
                );
            }
            vec![Block::Quote(inner)]
        }
        Tag::CodeBlock(kind) => match parse_code_block(kind, events) {
            Block::Code {
                language: Some(language),
                text,
            } if language.eq_ignore_ascii_case("carousel") => parse_carousel(&text),
            block => vec![block],
        },
        Tag::HtmlBlock => {
            let raw = parse_raw_text(events);
            let trimmed = raw.trim_end_matches('\n');
            if trimmed.trim().is_empty() || is_html_comment(trimmed) {
                Vec::new()
            } else {
                vec![Block::Html(trimmed.to_owned())]
            }
        }
        Tag::List(first) => vec![parse_list(first, events)],
        Tag::Item => {
            // A bare item outside a list cannot happen; keep its blocks.
            vec![Block::Quote(parse_inner_blocks(events))]
        }
        Tag::FootnoteDefinition(label) => {
            let mut inner = parse_inner_blocks(events);
            let prefix = Inline::Strong(vec![Inline::Text(format!("[^{label}]: "))]);
            if let Some(Block::Paragraph(inlines)) = inner.first_mut() {
                inlines.insert(0, prefix);
                inner
            } else {
                let mut blocks = vec![Block::Paragraph(vec![prefix])];
                blocks.extend(inner);
                blocks
            }
        }
        Tag::Table(alignments) => vec![parse_table(alignments, events)],
        Tag::TableHead | Tag::TableRow | Tag::TableCell => {
            // Bare table parts cannot happen; keep their text as a paragraph.
            vec![Block::Paragraph(parse_inlines(events))]
        }
        Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. } => {
            let mut inlines = Vec::new();
            push_container_inline(&mut inlines, tag, events);
            vec![Block::Paragraph(inlines)]
        }
        Tag::Superscript | Tag::Subscript => {
            vec![Block::Paragraph(parse_inlines(events))]
        }
        Tag::DefinitionList => parse_inner_blocks(events),
        Tag::DefinitionListDefinition => {
            vec![Block::Quote(parse_inner_blocks(events))]
        }
        Tag::DefinitionListTitle => {
            vec![Block::Paragraph(vec![Inline::Strong(parse_inlines(
                events,
            ))])]
        }
        Tag::MetadataBlock(_) => {
            skip_container(events);
            Vec::new()
        }
    }
}

/// Parse blocks until the container's end tag, consuming the end tag.
fn parse_inner_blocks(events: &mut EventStream<'_>) -> Vec<Block> {
    let blocks = parse_blocks(events);
    consume_end(events);
    blocks
}

fn parse_inlines(events: &mut EventStream<'_>) -> Vec<Inline> {
    let mut inlines = Vec::new();
    while events.peek().is_some() {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Start(_)) => {
                let Some(Event::Start(tag)) = events.next() else {
                    break;
                };
                push_container_inline(&mut inlines, tag, events);
            }
            Some(_) => {
                let Some(event) = events.next() else {
                    break;
                };
                push_single_inline(&mut inlines, event);
            }
        }
    }
    consume_end(events);
    inlines
}

fn push_text_inline(inlines: &mut Vec<Inline>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Inline::Text(existing)) = inlines.last_mut() {
        existing.push_str(text);
    } else {
        inlines.push(Inline::Text(text.to_owned()));
    }
}

fn push_container_inline(inlines: &mut Vec<Inline>, tag: Tag<'_>, events: &mut EventStream<'_>) {
    match tag {
        Tag::Emphasis => inlines.push(Inline::Emphasis(parse_inlines(events))),
        Tag::Strong => inlines.push(Inline::Strong(parse_inlines(events))),
        Tag::Strikethrough => inlines.push(Inline::Strike(parse_inlines(events))),
        Tag::Link {
            dest_url, title, ..
        } => {
            let children = parse_inlines(events);
            let children = if children.is_empty() {
                vec![Inline::Text(dest_url.to_string())]
            } else {
                children
            };
            inlines.push(Inline::Link {
                url: dest_url.to_string(),
                title: title.to_string(),
                children,
            });
        }
        Tag::Image { dest_url, .. } => {
            let children = parse_inlines(events);
            inlines.push(Inline::Image {
                url: dest_url.to_string(),
                alt: plain_text(&children),
            });
        }
        // Block containers inside inline content cannot happen; flatten their
        // text so nothing is lost.
        _ => inlines.extend(parse_inlines(events)),
    }
}

fn push_single_inline(inlines: &mut Vec<Inline>, event: Event<'_>) {
    match event {
        Event::Text(text) => push_text_inline(inlines, &text),
        Event::Code(code) => inlines.push(Inline::Code(code.to_string())),
        Event::Html(html) | Event::InlineHtml(html) => {
            if is_html_break(&html) {
                inlines.push(Inline::Break);
            } else if !is_html_comment(&html) {
                inlines.push(Inline::Html(html.to_string()));
            }
        }
        Event::SoftBreak => push_text_inline(inlines, " "),
        Event::HardBreak => inlines.push(Inline::Break),
        Event::TaskListMarker(checked) => inlines.push(Inline::Task(checked)),
        Event::FootnoteReference(label) => push_text_inline(inlines, &format!("[^{label}]")),
        Event::InlineMath(math) | Event::DisplayMath(math) => {
            inlines.push(Inline::Code(math.to_string()));
        }
        Event::Rule | Event::Start(_) | Event::End(_) => {}
    }
}

fn parse_code_block(kind: CodeBlockKind<'_>, events: &mut EventStream<'_>) -> Block {
    let language = match &kind {
        CodeBlockKind::Fenced(info) => info.split([' ', '\t']).find(|word| !word.is_empty()),
        CodeBlockKind::Indented => None,
    }
    .map(str::to_owned);
    let mut text = String::new();
    loop {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::SoftBreak) | Some(Event::HardBreak) => {
                events.next();
                text.push('\n');
            }
            Some(_) => match events.next() {
                Some(Event::Text(chunk)) | Some(Event::Html(chunk)) => text.push_str(&chunk),
                Some(Event::Code(chunk)) => text.push_str(&chunk),
                _ => {}
            },
        }
    }
    consume_end(events);
    Block::Code {
        language,
        text: text.strip_suffix('\n').unwrap_or(&text).to_owned(),
    }
}

/// The slides of a carousel fence, one after another.
///
/// Antigravity's agent writes walkthroughs with a ` ````carousel ` fence whose
/// body is Markdown, slides split by `<!-- slide -->` lines; its own viewer
/// pages through them. Read as CommonMark it is a code block, so every
/// screenshot showed up as `![alt](path)` source. A reader has nothing to
/// click through, so each slide is parsed as Markdown and they follow one
/// another; their images, links and headings then work like any others.
fn parse_carousel(body: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut slide = String::new();
    for line in body.split_inclusive('\n') {
        if is_slide_marker(line) {
            blocks.extend(parse_markdown(&slide));
            slide.clear();
        } else {
            slide.push_str(line);
        }
    }
    blocks.extend(parse_markdown(&slide));
    blocks
}

fn is_slide_marker(line: &str) -> bool {
    line.trim()
        .strip_prefix("<!--")
        .and_then(|rest| rest.strip_suffix("-->"))
        .is_some_and(|inner| inner.trim().eq_ignore_ascii_case("slide"))
}

fn parse_raw_text(events: &mut EventStream<'_>) -> String {
    let mut text = String::new();
    loop {
        match events.next() {
            None | Some(Event::End(_)) => break,
            Some(Event::Text(chunk))
            | Some(Event::Html(chunk))
            | Some(Event::InlineHtml(chunk))
            | Some(Event::Code(chunk)) => text.push_str(&chunk),
            Some(Event::SoftBreak) | Some(Event::HardBreak) => text.push('\n'),
            Some(_) => {}
        }
    }
    text
}

fn parse_list(first: Option<u64>, events: &mut EventStream<'_>) -> Block {
    let mut items = Vec::new();
    loop {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Start(Tag::Item)) => {
                events.next();
                items.push(parse_inner_blocks(events));
            }
            // Anything else at item level is skipped to resynchronize.
            Some(_) => {
                events.next();
            }
        }
    }
    consume_end(events);
    Block::List {
        ordered: first.is_some(),
        start: first.unwrap_or(1),
        items,
    }
}

fn parse_table(alignments: Vec<Alignment>, events: &mut EventStream<'_>) -> Block {
    let alignments = alignments
        .into_iter()
        .map(TableAlign::from_pulldown)
        .collect();
    let mut head: Vec<Vec<Inline>> = Vec::new();
    let mut rows: Vec<Vec<Vec<Inline>>> = Vec::new();
    loop {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Start(Tag::TableHead)) => {
                events.next();
                // A GFM table has exactly one header row; anything more is
                // folded into the body so no cell is lost.
                let mut section = parse_table_section(events);
                if !section.is_empty() {
                    head = section.remove(0);
                }
                rows.extend(section);
                consume_end(events);
            }
            Some(Event::Start(Tag::TableRow)) => {
                rows.push(parse_table_row(events));
            }
            // Anything else at row level is skipped to resynchronize.
            Some(_) => {
                events.next();
            }
        }
    }
    consume_end(events);
    Block::Table {
        alignments,
        head,
        rows,
    }
}

fn parse_table_section(events: &mut EventStream<'_>) -> Vec<Vec<Vec<Inline>>> {
    // Head cells arrive bare (no TableRow wrapper) while body cells are
    // row-wrapped; accept both so neither form drops cells.
    let mut rows = Vec::new();
    let mut current: Option<Vec<Vec<Inline>>> = None;
    loop {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Start(Tag::TableRow)) => {
                if let Some(row) = current.take() {
                    rows.push(row);
                }
                rows.push(parse_table_row(events));
            }
            Some(Event::Start(Tag::TableCell)) => {
                events.next();
                current
                    .get_or_insert_with(Vec::new)
                    .push(parse_inlines(events));
            }
            Some(_) => {
                events.next();
            }
        }
    }
    if let Some(row) = current.take() {
        rows.push(row);
    }
    rows
}

fn parse_table_row(events: &mut EventStream<'_>) -> Vec<Vec<Inline>> {
    events.next(); // consume Start(TableRow)
    let mut cells = Vec::new();
    loop {
        match events.peek() {
            None | Some(Event::End(_)) => break,
            Some(Event::Start(Tag::TableCell)) => {
                events.next();
                cells.push(parse_inlines(events));
            }
            Some(_) => {
                events.next();
            }
        }
    }
    consume_end(events);
    cells
}

fn skip_container(events: &mut EventStream<'_>) {
    let mut depth = 0usize;
    for event in events.by_ref() {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => break,
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
}

fn consume_end(events: &mut EventStream<'_>) {
    if matches!(events.peek(), Some(Event::End(_))) {
        events.next();
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// The printable text of an inline run, without styling.
pub fn plain_text(inlines: &[Inline]) -> String {
    let mut text = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(content) | Inline::Code(content) | Inline::Html(content) => {
                text.push_str(content)
            }
            Inline::Break => text.push('\n'),
            Inline::Emphasis(children) | Inline::Strong(children) | Inline::Strike(children) => {
                text.push_str(&plain_text(children))
            }
            Inline::Link { children, .. } => text.push_str(&plain_text(children)),
            Inline::Image { alt, .. } => text.push_str(alt),
            Inline::Task(checked) => text.push_str(if *checked { "[x] " } else { "[ ] " }),
        }
    }
    text
}

/// A GitHub-style heading slug for `#anchor` links.
pub fn slug(title: &str) -> String {
    let mut slug = String::with_capacity(title.len());
    let mut previous_dash = true;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
            previous_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !previous_dash {
            slug.push('-');
            previous_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::panic)]

    use super::*;

    fn parse_one(text: &str) -> Block {
        let blocks = parse_markdown(text);
        assert_eq!(blocks.len(), 1, "expected one block in {text:?}");
        blocks.into_iter().next().expect("one block")
    }

    #[test]
    fn heading_levels_and_paragraph_text() {
        assert!(matches!(
            parse_one("# Title\n"),
            Block::Heading { level: 1, .. }
        ));
        assert!(matches!(
            parse_one("###### Deep\n"),
            Block::Heading { level: 6, .. }
        ));
        let Block::Paragraph(inlines) = parse_one("Hello *world*.\n") else {
            panic!("expected a paragraph");
        };
        assert_eq!(plain_text(&inlines), "Hello world.");
    }

    #[test]
    fn soft_breaks_reflow_and_hard_breaks_split() {
        let Block::Paragraph(soft) = parse_one("first\nsecond\n") else {
            panic!("expected a paragraph");
        };
        assert!(!soft.contains(&Inline::Break));
        assert_eq!(plain_text(&soft), "first second");

        let Block::Paragraph(hard) = parse_one("first  \nsecond<br/>third\n") else {
            panic!("expected a paragraph");
        };
        assert_eq!(
            hard.iter()
                .filter(|inline| matches!(inline, Inline::Break))
                .count(),
            2
        );
        assert_eq!(plain_text(&hard), "first\nsecond\nthird");
    }

    #[test]
    fn tight_list_items_keep_inline_formatting_in_one_paragraph() {
        let Block::List { items, .. } =
            parse_one("- one *two* **three** [four](#anchor) `five`\n- next\n")
        else {
            panic!("expected a list");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0].len(),
            1,
            "tight list item with inline spans must stay one paragraph: {:?}",
            items[0]
        );
        let Block::Paragraph(inlines) = &items[0][0] else {
            panic!("expected paragraph");
        };
        assert!(inlines.iter().any(|i| matches!(i, Inline::Emphasis(_))));
        assert!(inlines.iter().any(|i| matches!(i, Inline::Strong(_))));
        assert!(inlines.iter().any(|i| matches!(i, Inline::Link { .. })));
        assert!(inlines.iter().any(|i| matches!(i, Inline::Code(_))));
    }

    #[test]
    fn html_comments_are_skipped_while_html_elements_render() {
        let blocks = parse_markdown("<!-- hidden comment -->\n\n<div>x</div>\n");
        assert_eq!(blocks.len(), 1);
        assert!(matches!(blocks[0], Block::Html(_)));
    }

    #[test]
    fn inline_styles_nest() {
        let Block::Paragraph(inlines) = parse_one("**bold `code` and *ital* and ~~gone~~**\n")
        else {
            panic!("expected a paragraph");
        };
        let [Inline::Strong(children)] = inlines.as_slice() else {
            panic!("expected one strong run, got {inlines:?}");
        };
        assert!(
            children
                .iter()
                .any(|child| matches!(child, Inline::Code(_)))
        );
        assert!(
            children
                .iter()
                .any(|child| matches!(child, Inline::Emphasis(_)))
        );
        assert!(
            children
                .iter()
                .any(|child| matches!(child, Inline::Strike(_)))
        );
    }

    #[test]
    fn links_images_and_autolinks() {
        let Block::Paragraph(inlines) =
            parse_one("[text](https://example.com/a) ![alt](pic.png)\n")
        else {
            panic!("expected a paragraph");
        };
        assert!(matches!(
            &inlines[0],
            Inline::Link { url, .. } if url == "https://example.com/a"
        ));
        assert!(matches!(
            &inlines[2],
            Inline::Image { url, alt } if url == "pic.png" && alt == "alt"
        ));
        let Block::Paragraph(auto) = parse_one("<https://example.com/>\n") else {
            panic!("expected a paragraph");
        };
        assert!(matches!(
            &auto[0],
            Inline::Link { url, .. } if url == "https://example.com/"
        ));
    }

    #[test]
    fn task_markers_survive() {
        let Block::List { items, .. } = parse_one("- [ ] open\n- [x] done\n") else {
            panic!("expected a list");
        };
        assert_eq!(items.len(), 2);
        let first = plain_text(
            items[0]
                .iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines.clone()),
                    _ => None,
                })
                .expect("item paragraph")
                .as_slice(),
        );
        assert_eq!(first, "[ ] open");
    }

    #[test]
    fn ordered_lists_keep_their_start_and_nesting() {
        let Block::List {
            ordered,
            start,
            items,
        } = parse_one("3. first\n4. second\n   - nested\n")
        else {
            panic!("expected a list");
        };
        assert!(ordered);
        assert_eq!(start, 3);
        assert_eq!(items.len(), 2);
        assert!(
            items[1]
                .iter()
                .any(|block| matches!(block, Block::List { ordered: false, .. })),
            "expected a nested unordered list in {items:?}"
        );
    }

    #[test]
    fn fenced_code_keeps_its_language() {
        let Block::Code { language, text } = parse_one("```rust\nfn main() {}\n```\n") else {
            panic!("expected a code block");
        };
        assert_eq!(language.as_deref(), Some("rust"));
        assert_eq!(text, "fn main() {}");
        assert!(matches!(parse_one("    indented\n"), Block::Code { .. }));
    }

    #[test]
    fn carousel_fences_render_their_slides_as_markdown() {
        let blocks = parse_markdown(
            "````carousel\n![Bow](C:/pics/bow.png)\n<!-- slide -->\n![Stern](pics/stern.png)\n\
             <!--slide-->\n## Notes\n```rust\nfn main() {}\n```\n````\n\nAfter.\n",
        );
        let images: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                Block::Paragraph(inlines) => match inlines.as_slice() {
                    [Inline::Image { url, .. }] => Some(url.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(images, ["C:/pics/bow.png", "pics/stern.png"], "{blocks:?}");
        assert!(matches!(blocks[2], Block::Heading { level: 2, .. }));
        assert!(
            matches!(&blocks[3], Block::Code { language: Some(lang), .. } if lang == "rust"),
            "a fence inside a slide stays code: {blocks:?}"
        );
        assert!(matches!(&blocks[4], Block::Paragraph(_)));
        assert_eq!(blocks.len(), 5, "{blocks:?}");

        // Inside a quote too, and other fences are untouched.
        let quoted = parse_one("> ```carousel\n> ![a](a.png)\n> ```\n");
        let Block::Quote(inner) = quoted else {
            panic!("expected a quote");
        };
        assert!(matches!(&inner[0], Block::Paragraph(i) if matches!(i[0], Inline::Image { .. })));
        assert!(matches!(
            parse_one("```text\n![a](a.png)\n```\n"),
            Block::Code { .. }
        ));
    }

    #[test]
    fn tables_keep_alignment_and_header() {
        let Block::Table {
            alignments,
            head,
            rows,
        } = parse_one("| a | b |\n| :-- | --: |\n| 1 | 2 |\n")
        else {
            panic!("expected a table");
        };
        assert_eq!(alignments, vec![TableAlign::Left, TableAlign::Right]);
        assert_eq!(head.len(), 2);
        assert_eq!(plain_text(&head[0]), "a");
        assert_eq!(rows.len(), 1);
        assert_eq!(plain_text(&rows[0][1]), "2");
    }

    #[test]
    fn quotes_rules_and_html_blocks() {
        let blocks = parse_markdown("> quoted\n\n---\n\n<div>x</div>\n");
        assert!(matches!(blocks[0], Block::Quote(_)));
        assert!(matches!(blocks[1], Block::Rule));
        assert!(matches!(blocks[2], Block::Html(_)));
    }

    #[test]
    fn front_matter_is_skipped_and_footnotes_render() {
        let blocks = parse_markdown("---\ntitle: x\n---\n\nText[^a].\n\n[^a]: Note.\n");
        assert!(
            !plain_text(&[Inline::Text(
                blocks
                    .iter()
                    .map(|block| match block {
                        Block::Paragraph(inlines) => plain_text(inlines),
                        _ => String::new(),
                    })
                    .collect::<String>(),
            )])
            .contains("title: x"),
            "front matter must not render: {blocks:?}"
        );
        let dumped = format!("{blocks:?}");
        assert!(dumped.contains("[^a]"), "footnote markers kept: {dumped}");
    }

    #[test]
    fn heading_slugs_match_github_rules() {
        assert_eq!(slug("Hello, World!"), "hello-world");
        assert_eq!(slug("  Multiple   Spaces  "), "multiple-spaces");
        assert_eq!(slug("C++ & Rust"), "c-rust");
    }
}
