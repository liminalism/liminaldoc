//! IDML package export: styles, parent pages, spreads with threaded text frames,
//! story, anchored images, tables, and footnotes.
//!
//! The package is a stored (uncompressed) zip of the XML InDesign opens.

use docwrite_model::{Align, BlockKind, Book, Script};

use crate::snapshot::{
    PublicationSnapshot, PublishedBlock, PublishedItem, PublishedTable, SemanticStyle,
};

/// Inspection summary of a generated IDML package, used to verify structural integrity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdmlInspection {
    /// Archive member names in order.
    pub members: Vec<String>,
    /// Number of `<Spread>` files in `Spreads/`.
    pub spread_count: usize,
    /// Ordered `<TextFrame>` IDs in the threaded chain for `story_u1`.
    pub threaded_frames: Vec<String>,
    /// Paragraph style IDs defined in `Resources/Styles.xml`.
    pub paragraph_styles: Vec<String>,
}

/// Export `book` as an IDML package: styles, a parent spread, document spreads
/// with threaded text frames on the master's text area, and one story.
pub fn export_idml(book: &Book) -> Vec<u8> {
    let snapshot = PublicationSnapshot::from_book(book);
    export_idml_snapshot(&snapshot)
}

/// Export an already-normalized [`PublicationSnapshot`] as an IDML package.
pub fn export_idml_snapshot(snapshot: &PublicationSnapshot) -> Vec<u8> {
    let story = build_story_xml(snapshot);
    let styles = build_styles_xml(snapshot);
    let master = build_master_spread_xml(snapshot);

    // Estimate page count from character count and chapter count, then emit
    // spreads per page pair (2 pages per spread) with threaded text frames.
    let total_chars: usize = snapshot.blocks().map(|b| b.text.len()).sum();
    let estimated_pages = ((total_chars / 1800) + snapshot.chapters.len()).max(2);
    let spread_count = estimated_pages.div_ceil(2).max(1);
    let total_frames = spread_count * 2;

    let mut spreads: Vec<(String, String)> = Vec::with_capacity(spread_count);
    for s_idx in 1..=spread_count {
        let filename = format!("Spreads/Spread_u{s_idx}.xml");
        let xml = build_spread_xml(snapshot, s_idx, total_frames);
        spreads.push((filename, xml));
    }

    let mut spread_refs = String::new();
    for (filename, _) in &spreads {
        spread_refs.push_str(&format!("<idPkg:Spread src=\"{filename}\"/>\n"));
    }

    let designmap = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Document xmlns:idPkg="http://ns.adobe.com/AdobeInDesign/idml/1.0/packaging" DOMVersion="18.0" StoryList="story_u1">
<idPkg:Styles src="Resources/Styles.xml"/>
<idPkg:MasterSpread src="MasterSpreads/MasterSpread_u1.xml"/>
{spread_refs}<idPkg:Story src="Stories/Story_u1.xml"/>
<Properties>
<Label>
<KeyValuePair Key="title" Value="{}"/>
</Label>
</Properties>
<StoryList>
<Story Self="story_u1"/>
</StoryList>
</Document>
"#,
        xml_attr_escape(&snapshot.title)
    );

    let mut entries: Vec<(&str, &[u8])> = Vec::with_capacity(5 + spreads.len());
    entries.push(("mimetype", b"application/vnd.adobe.indesign-idml-package"));
    entries.push(("designmap.xml", designmap.as_bytes()));
    entries.push(("Resources/Styles.xml", styles.as_bytes()));
    entries.push(("MasterSpreads/MasterSpread_u1.xml", master.as_bytes()));
    for (name, content) in &spreads {
        entries.push((name.as_str(), content.as_bytes()));
    }
    entries.push(("Stories/Story_u1.xml", story.as_bytes()));

    zip_stored(&entries)
}

fn build_story_xml(snapshot: &PublicationSnapshot) -> String {
    let mut story = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<idPkg:Story xmlns:idPkg="http://ns.adobe.com/AdobeInDesign/idml/1.0/packaging" DOMVersion="18.0">
<Story Self="story_u1" TrackChanges="false">
"#,
    );
    for chapter in &snapshot.chapters {
        for item in chapter.items() {
            match item {
                PublishedItem::Block(block) => write_story_block(&block, &mut story),
                PublishedItem::Table(table) => write_story_table(&table, &mut story),
            }
        }
    }
    story.push_str("</Story></idPkg:Story>");
    story
}

fn write_story_block(block: &PublishedBlock, story: &mut String) {
    let style_id = block.semantic_style.style_id();
    story.push_str(&format!(
        "<ParagraphStyleRange AppliedParagraphStyle=\"ParagraphStyle/{style_id}\">"
    ));
    if let BlockKind::Image { asset } = &block.kind {
        let href = asset
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map_or_else(
                || "file://assets/image".to_string(),
                |p| format!("file://assets/{}", xml_attr_escape(p)),
            );
        story.push_str(&format!(
            "<AnchoredObject><Image href=\"{href}\"/></AnchoredObject>"
        ));
    }

    if matches!(block.kind, BlockKind::SceneBreak) && block.text.trim().is_empty() {
        story.push_str("<CharacterStyleRange AppliedCharacterStyle=\"CharacterStyle/$ID/[No character style]\"><Content>* * *</Content><Br/></CharacterStyleRange>");
    } else if block.runs.is_empty() {
        story.push_str("<CharacterStyleRange AppliedCharacterStyle=\"CharacterStyle/$ID/[No character style]\">");
        story.push_str(&format!("<Content>{}</Content><Br/>", xml_escape(&block.text)));
        story.push_str("</CharacterStyleRange>");
    } else {
        let chars: Vec<char> = block.text.chars().collect();
        let run_count = block.runs.len();
        for (idx, run) in block.runs.iter().enumerate() {
            let piece: String = chars
                .get(run.start..run.end.min(chars.len()))
                .map_or_else(String::new, |slice| slice.iter().collect());
            let cstyle = character_style_for_marks(&run.marks);
            story.push_str(&format!(
                "<CharacterStyleRange AppliedCharacterStyle=\"{cstyle}\"><Content>{}</Content>",
                xml_escape(&piece)
            ));
            if idx + 1 == run_count && block.note.is_none() {
                story.push_str("<Br/>");
            }
            story.push_str("</CharacterStyleRange>");
        }
    }

    if let Some(note) = &block.note {
        story.push_str("<Footnote><ParagraphStyleRange AppliedParagraphStyle=\"ParagraphStyle/Footnote\"><CharacterStyleRange AppliedCharacterStyle=\"CharacterStyle/$ID/[No character style]\"><Content>");
        story.push_str(&xml_escape(&note.text));
        story.push_str("</Content></CharacterStyleRange></ParagraphStyleRange></Footnote>");
        story.push_str("<CharacterStyleRange AppliedCharacterStyle=\"CharacterStyle/$ID/[No character style]\"><Br/></CharacterStyleRange>");
    }
    story.push_str("</ParagraphStyleRange>\n");
}

fn write_story_table(table: &PublishedTable, story: &mut String) {
    let row_count = table.rows.len();
    let col_count = table.columns.max(1);
    story.push_str(&format!(
        "<ParagraphStyleRange AppliedParagraphStyle=\"ParagraphStyle/Body\"><CharacterStyleRange AppliedCharacterStyle=\"CharacterStyle/$ID/[No character style]\"><Table Self=\"table_u{}\" BodyRowCount=\"{row_count}\" ColumnCount=\"{col_count}\">",
        table.table_id
    ));
    for (r_idx, row) in table.rows.iter().enumerate() {
        story.push_str(&format!(
            "<Row Self=\"table_u{}_r{r_idx}\" Name=\"{r_idx}\"/>",
            table.table_id
        ));
        for cell in row {
            story.push_str(&format!(
                "<Cell Self=\"table_u{}_r{r_idx}_c{}\" Name=\"{}:{r_idx}\" ColumnSpan=\"{}\" RowSpan=\"{}\">",
                table.table_id, cell.column, cell.column, cell.col_span, cell.row_span
            ));
            for para in &cell.paragraphs {
                write_story_block(para, story);
            }
            story.push_str("</Cell>");
        }
    }
    story.push_str("</Table><Br/></CharacterStyleRange></ParagraphStyleRange>\n");
}

fn character_style_for_marks(marks: &docwrite_model::RunMarks) -> &'static str {
    if marks.bold && marks.italic {
        "CharacterStyle/BoldItalic"
    } else if marks.bold {
        "CharacterStyle/Bold"
    } else if marks.italic {
        "CharacterStyle/Italic"
    } else if marks.small_caps {
        "CharacterStyle/SmallCaps"
    } else {
        match marks.script {
            Script::Super => "CharacterStyle/Superscript",
            Script::Sub => "CharacterStyle/Subscript",
            Script::Normal => {
                if marks.citation.is_some() {
                    "CharacterStyle/Citation"
                } else {
                    "CharacterStyle/$ID/[No character style]"
                }
            }
        }
    }
}

fn build_styles_xml(snapshot: &PublicationSnapshot) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<idPkg:Styles xmlns:idPkg="http://ns.adobe.com/AdobeInDesign/idml/1.0/packaging" DOMVersion="18.0">
<RootParagraphStyleGroup Self="uga">
"#,
    );
    let semantic_styles = [
        SemanticStyle::Body,
        SemanticStyle::FirstParagraph,
        SemanticStyle::ChapterTitle,
        SemanticStyle::Subhead,
        SemanticStyle::BlockQuote,
        SemanticStyle::Epigraph,
        SemanticStyle::Image,
        SemanticStyle::Caption,
        SemanticStyle::Verse,
        SemanticStyle::BibliographyEntry,
        SemanticStyle::SceneBreak,
        SemanticStyle::TableCell,
    ];
    for sem in semantic_styles {
        let model_style = snapshot.style(sem.display_name());
        let align = match model_style.align {
            Align::Left => "LeftAlign",
            Align::Justify => "LeftJustified",
            Align::Center => "CenterAlign",
            Align::Right => "RightAlign",
        };
        xml.push_str(&format!(
            "<ParagraphStyle Self=\"ParagraphStyle/{id}\" Name=\"{name}\" PointSize=\"{size}\" FirstLineIndent=\"{first}\" LeftIndent=\"{left}\" RightIndent=\"{right}\" SpaceBefore=\"{before}\" SpaceAfter=\"{after}\" Justification=\"{align}\" Hyphenation=\"{hyph}\"><Properties><Leading type=\"unit\">{lead}</Leading></Properties></ParagraphStyle>\n",
            id = sem.style_id(),
            name = sem.display_name(),
            size = model_style.size_pt,
            lead = model_style.leading_pt,
            first = model_style.first_indent_pt,
            left = model_style.left_indent_pt,
            right = model_style.right_indent_pt,
            before = model_style.space_before_pt,
            after = model_style.space_after_pt,
            hyph = model_style.hyphenate,
        ));
    }
    xml.push_str(
        r#"<ParagraphStyle Self="ParagraphStyle/Footnote" Name="Footnote" PointSize="10" Justification="LeftJustified"><Properties><Leading type="unit">13</Leading></Properties></ParagraphStyle>
</RootParagraphStyleGroup>
<RootCharacterStyleGroup Self="ugb">
<CharacterStyle Self="CharacterStyle/$ID/[No character style]" Name="[No character style]"/>
<CharacterStyle Self="CharacterStyle/Bold" Name="Bold" FontStyle="Bold"/>
<CharacterStyle Self="CharacterStyle/Italic" Name="Italic" FontStyle="Italic"/>
<CharacterStyle Self="CharacterStyle/BoldItalic" Name="Bold Italic" FontStyle="Bold Italic"/>
<CharacterStyle Self="CharacterStyle/SmallCaps" Name="Small Caps" Capitalization="SmallCaps"/>
<CharacterStyle Self="CharacterStyle/Superscript" Name="Superscript" Position="Superscript"/>
<CharacterStyle Self="CharacterStyle/Subscript" Name="Subscript" Position="Subscript"/>
<CharacterStyle Self="CharacterStyle/Citation" Name="Citation"/>
</RootCharacterStyleGroup>
</idPkg:Styles>"#,
    );
    xml
}

fn build_master_spread_xml(snapshot: &PublicationSnapshot) -> String {
    let m = &snapshot.primary_master;
    let w = m.width_pt;
    let h = m.height_pt;
    let top = m.margin_top;
    let bottom = m.margin_bottom;
    let inner = m.margin_inner;
    let outer = m.margin_outer;
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<idPkg:MasterSpread xmlns:idPkg="http://ns.adobe.com/AdobeInDesign/idml/1.0/packaging" DOMVersion="18.0">
<MasterSpread Self="MasterSpread/ParentPage" Name="Right Body" NamePrefix="A" PageCount="2">
<Page Self="Page/ParentVerso" Name="Verso" AppliedMaster="n" GeometricBounds="0 0 {h} {w}" ItemTransform="1 0 0 1 -{w} 0">
<MarginPreference Top="{top}" Bottom="{bottom}" Left="{outer}" Right="{inner}" ColumnCount="1" ColumnGutter="12"/>
</Page>
<Page Self="Page/Parent" Name="Parent" AppliedMaster="n" GeometricBounds="0 0 {h} {w}" ItemTransform="1 0 0 1 0 0">
<MarginPreference Top="{top}" Bottom="{bottom}" Left="{inner}" Right="{outer}" ColumnCount="1" ColumnGutter="12"/>
</Page>
</MasterSpread>
</idPkg:MasterSpread>"#
    )
}

fn build_spread_xml(
    snapshot: &PublicationSnapshot,
    spread_index: usize,
    total_frames: usize,
) -> String {
    let m = &snapshot.primary_master;
    let w = m.width_pt;
    let h = m.height_pt;
    let top = m.margin_top;
    let bottom = m.margin_bottom;
    let inner = m.margin_inner;
    let outer = m.margin_outer;
    let text_bottom = (h - bottom).max(top + 12.0);

    let left_page_num = (spread_index - 1) * 2 + 1;
    let right_page_num = left_page_num + 1;

    let left_prev = if left_page_num == 1 {
        "n".to_string()
    } else {
        format!("tf_u{}", left_page_num - 1)
    };
    let left_next = format!("tf_u{right_page_num}");
    let right_prev = format!("tf_u{left_page_num}");
    let right_next = if right_page_num >= total_frames {
        "n".to_string()
    } else {
        format!("tf_u{}", right_page_num + 1)
    };

    // Verso text area: [-w + outer, top] to [-inner, text_bottom]
    let v_left = -w + outer;
    let v_right = -inner;
    // Recto text area: [inner, top] to [w - outer, text_bottom]
    let r_left = inner;
    let r_right = (w - outer).max(inner + 12.0);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<idPkg:Spread xmlns:idPkg="http://ns.adobe.com/AdobeInDesign/idml/1.0/packaging" DOMVersion="18.0">
<Spread Self="Spread_u{spread_index}" PageCount="2" BindingLocation="1">
<Page Self="page_u{left_page_num}" Name="{left_page_num}" AppliedMaster="MasterSpread/ParentPage" GeometricBounds="0 0 {h} {w}" ItemTransform="1 0 0 1 -{w} 0">
<MarginPreference Top="{top}" Bottom="{bottom}" Left="{outer}" Right="{inner}" ColumnCount="1" ColumnGutter="12"/>
</Page>
<Page Self="page_u{right_page_num}" Name="{right_page_num}" AppliedMaster="MasterSpread/ParentPage" GeometricBounds="0 0 {h} {w}" ItemTransform="1 0 0 1 0 0">
<MarginPreference Top="{top}" Bottom="{bottom}" Left="{inner}" Right="{outer}" ColumnCount="1" ColumnGutter="12"/>
</Page>
<TextFrame Self="tf_u{left_page_num}" ParentStory="story_u1" PreviousTextFrame="{left_prev}" NextTextFrame="{left_next}" ContentType="TextType">
<Properties>
<PathGeometry>
<GeometryPathType PathOpen="false">
<PathPointArray>
<PathPointType Anchor="{v_left} {top}" LeftDirection="{v_left} {top}" RightDirection="{v_left} {top}"/>
<PathPointType Anchor="{v_left} {text_bottom}" LeftDirection="{v_left} {text_bottom}" RightDirection="{v_left} {text_bottom}"/>
<PathPointType Anchor="{v_right} {text_bottom}" LeftDirection="{v_right} {text_bottom}" RightDirection="{v_right} {text_bottom}"/>
<PathPointType Anchor="{v_right} {top}" LeftDirection="{v_right} {top}" RightDirection="{v_right} {top}"/>
</PathPointArray>
</GeometryPathType>
</PathGeometry>
</Properties>
</TextFrame>
<TextFrame Self="tf_u{right_page_num}" ParentStory="story_u1" PreviousTextFrame="{right_prev}" NextTextFrame="{right_next}" ContentType="TextType">
<Properties>
<PathGeometry>
<GeometryPathType PathOpen="false">
<PathPointArray>
<PathPointType Anchor="{r_left} {top}" LeftDirection="{r_left} {top}" RightDirection="{r_left} {top}"/>
<PathPointType Anchor="{r_left} {text_bottom}" LeftDirection="{r_left} {text_bottom}" RightDirection="{r_left} {text_bottom}"/>
<PathPointType Anchor="{r_right} {text_bottom}" LeftDirection="{r_right} {text_bottom}" RightDirection="{r_right} {text_bottom}"/>
<PathPointType Anchor="{r_right} {top}" LeftDirection="{r_right} {top}" RightDirection="{r_right} {top}"/>
</PathPointArray>
</GeometryPathType>
</PathGeometry>
</Properties>
</TextFrame>
</Spread>
</idPkg:Spread>"#
    )
}

/// Validate an IDML package's ZIP structure, CRC-32 checksums, `designmap.xml`
/// references, styles, master spreads, and unbroken `TextFrame` threading chain.
pub fn validate_idml_package(bytes: &[u8]) -> Result<IdmlInspection, String> {
    let mut at = 0usize;
    let mut members: Vec<(String, String)> = Vec::new();
    while at + 30 <= bytes.len()
        && u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
            == 0x0403_4b50
    {
        let expected_crc =
            u32::from_le_bytes([bytes[at + 14], bytes[at + 15], bytes[at + 16], bytes[at + 17]]);
        let size =
            u32::from_le_bytes([bytes[at + 18], bytes[at + 19], bytes[at + 20], bytes[at + 21]])
                as usize;
        let name_len = u16::from_le_bytes([bytes[at + 26], bytes[at + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[at + 28], bytes[at + 29]]) as usize;
        let name_start = at + 30;
        let data_start = name_start + name_len + extra_len;
        let data_end = data_start + size;
        if data_end > bytes.len() {
            return Err("truncated zip entry in IDML package".into());
        }
        let name = std::str::from_utf8(&bytes[name_start..name_start + name_len])
            .map_err(|_| "non-UTF-8 member name in IDML".to_string())?
            .to_string();
        let data = &bytes[data_start..data_end];
        if crc32(data) != expected_crc {
            return Err(format!("CRC-32 mismatch on IDML member {name}"));
        }
        let text = std::str::from_utf8(data)
            .map_err(|_| format!("IDML member {name} is not valid UTF-8"))?
            .to_string();
        members.push((name, text));
        at = data_end;
    }

    if members.first().map(|(n, _)| n.as_str()) != Some("mimetype") {
        return Err("first IDML member must be mimetype".into());
    }
    if members[0].1 != "application/vnd.adobe.indesign-idml-package" {
        return Err("invalid IDML mimetype".into());
    }

    let find_member = |name: &str| -> Result<&str, String> {
        members
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, content)| content.as_str())
            .ok_or_else(|| format!("missing IDML member {name}"))
    };

    let designmap = find_member("designmap.xml")?;
    let styles_xml = find_member("Resources/Styles.xml")?;
    let _master_xml = find_member("MasterSpreads/MasterSpread_u1.xml")?;
    let _story_xml = find_member("Stories/Story_u1.xml")?;

    let mut paragraph_styles = Vec::new();
    for part in styles_xml.split("<ParagraphStyle Self=\"").skip(1) {
        if let Some((style_id, _)) = part.split_once('"') {
            paragraph_styles.push(style_id.to_string());
        }
    }

    let mut spread_count = 0usize;
    let mut frames: Vec<(String, String, String)> = Vec::new();
    for (name, xml) in &members {
        if name.starts_with("Spreads/") {
            spread_count += 1;
            if !designmap.contains(name) {
                return Err(format!("designmap.xml does not reference {name}"));
            }
            for chunk in xml.split("<TextFrame ").skip(1) {
                let Some((attrs, _)) = chunk.split_once('>') else {
                    continue;
                };
                let extract = |attr: &str| -> Option<String> {
                    let needle = format!("{attr}=\"");
                    let start = attrs.find(&needle)? + needle.len();
                    let end = attrs[start..].find('"')? + start;
                    Some(attrs[start..end].to_string())
                };
                if let (Some(id), Some(prev), Some(next), Some(story)) = (
                    extract("Self"),
                    extract("PreviousTextFrame"),
                    extract("NextTextFrame"),
                    extract("ParentStory"),
                ) {
                    if story != "story_u1" {
                        return Err(format!("TextFrame {id} has unexpected ParentStory {story}"));
                    }
                    frames.push((id, prev, next));
                }
            }
        }
    }

    if spread_count == 0 {
        return Err("IDML package has no Spreads/ members".into());
    }
    if frames.is_empty() {
        return Err("IDML package has no threaded TextFrame elements".into());
    }

    // Verify the doubly linked threading chain from first ("n") to last ("n").
    for idx in 0..frames.len() {
        let (id, prev, next) = &frames[idx];
        let expected_prev = if idx == 0 {
            "n"
        } else {
            frames[idx - 1].0.as_str()
        };
        let expected_next = if idx + 1 == frames.len() {
            "n"
        } else {
            frames[idx + 1].0.as_str()
        };
        if prev != expected_prev {
            return Err(format!(
                "TextFrame {id} PreviousTextFrame is {prev}, expected {expected_prev}"
            ));
        }
        if next != expected_next {
            return Err(format!(
                "TextFrame {id} NextTextFrame is {next}, expected {expected_next}"
            ));
        }
    }

    Ok(IdmlInspection {
        members: members.into_iter().map(|(n, _)| n).collect(),
        spread_count,
        threaded_frames: frames.into_iter().map(|(id, _, _)| id).collect(),
        paragraph_styles,
    })
}

pub(crate) fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(crate) fn xml_attr_escape(text: &str) -> String {
    xml_escape(text).replace('"', "&quot;")
}

/// CRC-32 (IEEE 802.3), as the zip format records it for every member.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

pub(crate) fn zip_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = body.len() as u32;
        let crc = crc32(data);
        body.extend_from_slice(&0x04034b50u32.to_le_bytes());
        body.extend_from_slice(&20u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&crc.to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&(name.len() as u16).to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(data);

        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_start = body.len() as u32;
    body.extend_from_slice(&central);
    body.extend_from_slice(&0x06054b50u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&(files.len() as u16).to_le_bytes());
    body.extend_from_slice(&(files.len() as u16).to_le_bytes());
    body.extend_from_slice(&(central.len() as u32).to_le_bytes());
    body.extend_from_slice(&central_start.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn every_member_records_its_crc_and_the_designmap_is_one_element() {
        let mut book = Book::new("Quote \"A\" & B");
        let _ = book.insert("Hello.");
        let zip = export_idml(&book);
        let mut at = 0;
        let mut members = 0;
        while u32_at(&zip, at) == 0x0403_4b50 {
            let size = u32_at(&zip, at + 18) as usize;
            let name_len = u16::from_le_bytes([zip[at + 26], zip[at + 27]]) as usize;
            let data = at + 30 + name_len;
            assert_eq!(u32_at(&zip, at + 14), crc32(&zip[data..data + size]));
            if &zip[at + 30..data] == b"designmap.xml" {
                let xml = std::str::from_utf8(&zip[data..data + size]).unwrap();
                assert!(xml.trim_end().ends_with("</Document>"));
                assert_eq!(xml.matches("</Document>").count(), 1);
                assert!(xml.contains("Quote &quot;A&quot; &amp; B"));
            }
            members += 1;
            at = data + size;
        }
        assert!(members >= 6);
        let inspection = validate_idml_package(&zip).unwrap();
        assert!(inspection.spread_count >= 1);
        assert_eq!(inspection.threaded_frames, vec!["tf_u1", "tf_u2"]);
    }
}
