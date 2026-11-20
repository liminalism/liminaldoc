//! The resizable Book Map, its tab, and the full-screen writing mode.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use docwrite_app::{
    Action, CursorBlink, Editor, NIGHT, PAPER, PageMargins, PointerShape, SANZO_EARTH, SANZO_SEA,
    SettingKind, WARM, WORDPERFECT,
};

#[test]
fn page_theme_cycles_through_the_viewer_palettes() {
    let mut editor = Editor::new();
    for theme in [NIGHT, WARM, SANZO_EARTH, SANZO_SEA, PAPER] {
        editor.cycle_theme();
        assert_eq!(editor.theme(), theme);
    }
}

fn painted(editor: &mut Editor) -> liminalkit_raster::WindowBuffer {
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);
    frame
}

fn drag(editor: &mut Editor, from: f32, to: f32) {
    editor.hover(from, 300.0);
    editor.pointer(true);
    editor.hover(to, 300.0);
    editor.pointer(false);
}

#[test]
fn the_book_map_resizes_folds_into_a_tab_and_comes_back() {
    let mut editor = Editor::new();
    editor.new_chapter("Two");
    painted(&mut editor);
    let start = editor.sidebar_logical_width();
    editor.hover(start, 300.0);
    assert_eq!(editor.pointer_shape(), PointerShape::ResizeColumn);

    drag(&mut editor, start, 360.0);
    assert_eq!(editor.sidebar_logical_width(), 360.0, "dragged wider");
    let frame = painted(&mut editor);
    let row = frame.pixels[(40 * 1100 + 340) as usize];
    assert_ne!(row, PAPER.desk, "the map paints out to its new edge");

    drag(&mut editor, 360.0, 30.0);
    assert!(editor.sidebar_collapsed(), "dropped narrow, it folds away");
    assert_eq!(editor.sidebar_logical_width(), 0.0);
    let frame = painted(&mut editor);
    let page_edge = frame.pixels[(400 * 1100 + 60) as usize];
    assert_eq!(page_edge, PAPER.page, "the page uses the reclaimed width");

    // The tab brings it back at the width it had.
    editor.hover(8.0, 50.0);
    assert_eq!(editor.pointer_shape(), PointerShape::Hand);
    editor.pointer(true);
    editor.pointer(false);
    assert!(!editor.sidebar_collapsed());
    assert_eq!(editor.sidebar_logical_width(), 360.0);

    editor.toggle_sidebar();
    assert!(editor.sidebar_collapsed());
    editor.toggle_sidebar();
    assert_eq!(editor.sidebar_logical_width(), 360.0);
}

#[test]
fn full_screen_uses_wordperfect_background_with_a_status_line() {
    let mut editor = Editor::new();
    editor.type_text(" More words for the page.");
    assert_eq!(editor.poll_fullscreen(), None);
    editor.toggle_fullscreen();
    assert!(editor.is_fullscreen());
    assert_eq!(
        editor.poll_fullscreen(),
        Some(true),
        "the window is asked once"
    );
    assert_eq!(editor.poll_fullscreen(), None);

    let frame = painted(&mut editor);
    assert_eq!(editor.theme(), WORDPERFECT);
    assert!(
        frame
            .pixels
            .iter()
            .all(|pixel| *pixel != PAPER.desk && *pixel != PAPER.page),
        "no desk, no paper, no Book Map"
    );
    let ink = frame
        .pixels
        .iter()
        .filter(|pixel| **pixel != WORDPERFECT.desk && **pixel != WORDPERFECT.rule)
        .count();
    assert!(ink > 500, "text is drawn: {ink}");
    // The page fits inside the screen, with the same blue field around it.
    assert!(editor.caret_area().is_some());
    // The status line's text sits in the bottom band.
    let bottom_ink = frame.pixels[(780 * 1100) as usize..]
        .iter()
        .filter(|pixel| **pixel != WORDPERFECT.desk)
        .count();
    assert!(bottom_ink > 50, "status line text: {bottom_ink}");

    editor.set_fullscreen(false);
    assert_eq!(editor.poll_fullscreen(), Some(false));
    painted(&mut editor);
    assert_eq!(editor.theme(), PAPER);
}

#[test]
fn full_screen_pages_stop_above_the_status_line() {
    let mut editor = Editor::new();
    let paragraph = "A paragraph long enough to wrap over a few lines of the page. ".repeat(4);
    for _ in 0..40 {
        editor.type_text(&format!("\n{paragraph}"));
    }
    editor.toggle_fullscreen();
    let frame = painted(&mut editor);
    let strip = &frame.pixels[(797 * 1100) as usize..];
    assert!(
        strip.iter().all(|pixel| *pixel == WORDPERFECT.desk),
        "no page ink reaches the status strip"
    );
}

#[test]
fn spread_view_shows_facing_pages_and_pages_by_spread() {
    let mut editor = Editor::new();
    let paragraph = "A paragraph long enough to wrap over a few lines of the page. ".repeat(4);
    for _ in 0..40 {
        editor.type_text(&format!("\n{paragraph}"));
    }
    let mut frame = liminalkit_raster::WindowBuffer::new(1400, 800);
    editor.paint(&mut frame);
    let pages = editor.pager().pages();
    assert!(pages >= 4, "{pages} pages");
    editor.set_spread(true);
    editor.jump_to_page(1);
    editor.paint(&mut frame);
    assert_eq!(
        editor.pager().scroll(),
        0.0,
        "page 1 stands alone, on the right"
    );
    editor.page_down();
    assert_eq!(
        editor.pager().scroll(),
        2.0,
        "then pages 2 and 3 face each other"
    );
    editor.page_down();
    assert_eq!(editor.pager().scroll(), 4.0);
    editor.page_up();
    assert_eq!(editor.pager().scroll(), 2.0);
    // Every page is reachable, the last included.
    editor.jump_to_page(pages);
    assert_eq!(editor.pager().scroll(), f64::from(pages / 2 * 2));
    editor.paint(&mut frame);
    // Two pages are drawn side by side: paper left and right of the middle.
    editor.jump_to_page(2);
    editor.paint(&mut frame);
    // Sample the blank upper margin, so glyph ink cannot affect the page bounds.
    let row = (editor.toolbar_height() as usize + 5) * 1400;
    let sidebar = editor.sidebar_logical_width() as usize;
    let middle = sidebar + (1400 - sidebar) / 2;
    let paper = |from: usize, to: usize| {
        (from..to)
            .filter(|x| frame.pixels[row + x] == PAPER.page)
            .count()
    };
    assert!(
        paper(middle - 400, middle) > 280,
        "the verso, left of the gutter"
    );
    assert!(
        paper(middle, middle + 400) > 280,
        "the recto, right of the gutter: {} paper pixels",
        paper(middle, middle + 400)
    );
    editor.set_spread(false);
    assert!(!editor.is_spread());
}

#[test]
fn font_families_cycle_and_reshape_the_book() {
    let mut editor = Editor::new();
    editor.type_text("A line set in every family.");
    painted(&mut editor);
    let first = editor.font_family_name().to_string();
    assert!(!first.is_empty());
    assert!(editor.pages_painted() >= 1);

    let mut names = vec![first.clone()];
    for _ in 0..10 {
        editor.cycle_font_family();
        painted(&mut editor);
        assert!(
            editor.pages_painted() >= 1,
            "the {} book paints",
            editor.font_family_name()
        );
        names.push(editor.font_family_name().to_string());
    }
    assert!(
        names[1..].contains(&first),
        "cycling returns to {first}: {names:?}"
    );
}

#[test]
fn the_book_map_waits_for_a_structure_and_chapters_stay_blank() {
    let mut editor = Editor::new();
    painted(&mut editor);
    assert!(!editor.has_map());
    assert_eq!(editor.sidebar_logical_width(), 0.0);
    editor.new_chapter("Two");
    painted(&mut editor);
    assert!(editor.has_map());
    assert!(editor.sidebar_logical_width() > 0.0);
    // The titles are inferred for the map, never written onto the pages.
    let document = editor.document().unwrap();
    for page in 1..=document.page_count() {
        let text = document.page_texts(page).concat();
        assert!(
            !text.contains("Two") && !text.contains("Chapter 1"),
            "page {page} holds {text:?}"
        );
    }
}

#[test]
fn typing_follows_the_caret_down_a_page_taller_than_the_window() {
    let mut editor = Editor::new_document("Draft");
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);
    for _ in 0..20 {
        editor.type_text("A line of manuscript text.\n");
        editor.paint(&mut frame);
    }
    let caret = editor.caret_area().unwrap();
    assert!(
        caret.y >= editor.toolbar_height() as f64 && caret.y + caret.height <= 800.0,
        "caret is visible: {caret:?}"
    );
    assert!(editor.pager().scroll() > 0.0);
}

#[test]
fn first_paragraph_starts_at_uniform_top_margin_in_small_and_fullscreen_windows() {
    let mut editor = Editor::new_document("Uniform start");
    editor.type_text("First paragraph\nSecond paragraph");
    editor.move_document_start(false);

    let mut small = liminalkit_raster::WindowBuffer::new(640, 480);
    editor.paint(&mut small);
    let small_offset = editor.caret_area().unwrap().y - f64::from(editor.toolbar_height() + 3);

    for (w, h) in [(1100, 800), (1920, 1080), (2560, 1440)] {
        let mut large = liminalkit_raster::WindowBuffer::new(w, h);
        editor.paint(&mut large);
        let large_offset = editor.caret_area().unwrap().y - f64::from(editor.toolbar_height() + 3);
        assert!(
            (large_offset - small_offset).abs() <= 2.0,
            "expected uniform top margin at {w}x{h}: small={small_offset}, large={large_offset}"
        );
    }

    editor.set_fullscreen(true);
    let mut full = liminalkit_raster::WindowBuffer::new(1920, 1080);
    editor.paint(&mut full);
    let full_offset = editor.caret_area().unwrap().y - 3.0;
    assert!(
        (full_offset - small_offset).abs() <= 2.0,
        "expected uniform top margin in WP51 fullscreen: small={small_offset}, full={full_offset}"
    );
}

#[test]
fn cursor_blinks_slowly_by_default_and_resets_on_typing() {
    use std::time::Duration;
    let mut editor = Editor::new_document("Blink");
    assert_eq!(editor.cursor_blink(), CursorBlink::Slow);
    assert_eq!(
        editor.cursor_blink_interval(),
        Some(Duration::from_millis(750))
    );
    assert!(editor.caret_visible());

    let mut frame_on = liminalkit_raster::WindowBuffer::new(800, 600);
    editor.paint(&mut frame_on);
    let caret = editor.caret_area().unwrap();
    let sample = ((caret.y as usize + 2) * 800) + caret.x as usize;
    assert_eq!(frame_on.pixels[sample], PAPER.ink);

    assert!(editor.advance_cursor_blink(Duration::from_millis(750)));
    assert!(!editor.caret_visible());
    let mut frame_off = liminalkit_raster::WindowBuffer::new(800, 600);
    editor.paint(&mut frame_off);
    assert!(
        editor.caret_area().is_some(),
        "IME caret area stays populated while blinked off"
    );
    assert_eq!(frame_off.pixels[sample], PAPER.page);

    editor.type_text("a");
    assert!(editor.caret_visible(), "typing resets the blink to visible");
}

#[test]
fn wp51_fullscreen_button_and_settings_pane_configure_the_writer() {
    let mut editor = Editor::new();
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);

    let wp_btn = editor
        .toolbar_buttons(1100)
        .into_iter()
        .find(|b| b.action == Action::Fullscreen)
        .expect("WP51 toolbar button");
    assert_eq!(wp_btn.label, "WP51");
    editor.hover(
        (wp_btn.x + wp_btn.w / 2) as f32,
        (wp_btn.y + wp_btn.h / 2) as f32,
    );
    editor.pointer(true);
    editor.pointer(false);
    assert!(editor.is_fullscreen());
    editor.set_fullscreen(false);

    let set_btn = editor
        .toolbar_buttons(1100)
        .into_iter()
        .find(|b| b.action == Action::Settings)
        .expect("Settings toolbar button");
    editor.hover(
        (set_btn.x + set_btn.w / 2) as f32,
        (set_btn.y + set_btn.h / 2) as f32,
    );
    editor.pointer(true);
    editor.pointer(false);
    assert!(editor.settings_open());
    editor.paint(&mut frame);

    let click_setting = |editor: &mut Editor, kind: SettingKind| {
        let row = editor
            .settings_rows(1100)
            .into_iter()
            .find(|r| r.kind == kind)
            .expect("setting row");
        editor.hover((row.x + row.w / 2) as f32, (row.y + row.h / 2) as f32);
        editor.pointer(true);
        editor.pointer(false);
    };

    click_setting(&mut editor, SettingKind::CursorBlink);
    assert_eq!(editor.cursor_blink(), CursorBlink::Fast);

    click_setting(&mut editor, SettingKind::PageMargins);
    assert_eq!(editor.page_margins(), PageMargins::Wide);

    click_setting(&mut editor, SettingKind::Wp51Palette);
    assert!(!editor.wp51_blue());

    click_setting(&mut editor, SettingKind::Fullscreen);
    assert!(editor.is_fullscreen());
    assert_eq!(editor.theme(), PAPER);
}
