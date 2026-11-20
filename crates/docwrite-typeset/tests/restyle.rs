//! Changing Body and laying out again matches a fresh layout of the same text.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use docwrite_typeset::{Document, Face, Geometry, Paragraph, ParagraphStyle};

fn face() -> Face {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../../liminalkit/crates/liminalkit-test-fonts/fonts/NotoSans-Regular.ttf",
        "../../../liminalkit/crates/liminalkit-text/test-fonts/NotoSans-Regular.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(manifest.join(rel)) {
            return Face::parse(bytes).unwrap();
        }
    }
    panic!("NotoSans-Regular.ttf not found");
}

fn paras(text: &str) -> Vec<Paragraph> {
    (0..12)
        .map(|index| Paragraph {
            id: index,
            revision: 0,
            text: format!("{text} {index}"),
            style: ParagraphStyle::default(),
            note: None,
            note_is_endnote: false,
            note_mark: String::new(),
            runs: Vec::new(),
        })
        .collect()
}

#[test]
fn body_restyle_matches_a_fresh_layout() {
    let geometry = Geometry::one_line_pages();
    let mut edited = Document::new(face(), geometry, paras("Body")).unwrap();
    let restyled = edited.restyle_body(18.0, 32.0).unwrap();
    let mut fresh_geometry = geometry;
    fresh_geometry.font_size = 18.0;
    fresh_geometry.leading = 32.0;
    let fresh = Document::new(face(), fresh_geometry, paras("Body")).unwrap();
    let fresh_pages: Vec<_> = (1..=fresh.page_count())
        .map(|page| fresh.page_texts(page))
        .collect();
    assert_eq!(restyled, fresh_pages);
    println!(
        "body restyle at 18pt matches a fresh layout across {} pages",
        fresh.page_count()
    );
}
