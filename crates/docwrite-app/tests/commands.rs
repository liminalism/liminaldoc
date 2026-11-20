//! The commands the window binds: clipboard, undo, caret motion by line and
//! by pointer, files, autosave and export.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use docwrite_app::Editor;
use docwrite_model::{Position, Selection};

const PROSE: &str = "The archive kept its letters in bundles tied with string, and each \
bundle carried a date in a hand that changed over the years from careful to hurried.";

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("docwrite-commands-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn editor_with(paragraphs: usize) -> Editor {
    let mut editor = Editor::new();
    let body: Vec<String> = (0..paragraphs).map(|n| format!("{n}. {PROSE}")).collect();
    let first = editor.book().block_ids()[0];
    let len = editor.book().block_len(first).unwrap();
    editor
        .book_mut()
        .set_selection(Selection {
            anchor: Position::new(first, 0),
            focus: Position::new(first, len),
        })
        .unwrap();
    editor.paste_text(&body.join("\n"));
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);
    editor
}

fn caret(editor: &Editor) -> (usize, usize) {
    let focus = editor.book().selection().focus;
    let index = editor
        .book()
        .block_ids()
        .iter()
        .position(|id| *id == focus.block)
        .unwrap();
    (index, focus.offset)
}

#[test]
fn cut_paste_undo_redo_round_trip() {
    let mut editor = editor_with(3);
    let before = editor.book().plain_text();
    assert!(
        editor.copy_text().is_none(),
        "nothing selected, nothing copied"
    );
    let first = editor.book().block_ids()[0];
    editor
        .book_mut()
        .set_selection(Selection {
            anchor: Position::new(first, 0),
            focus: Position::new(first, 3),
        })
        .unwrap();
    assert_eq!(editor.copy_text().as_deref(), Some("0. "));
    let cut = editor.cut_text().unwrap();
    assert_eq!(cut, "0. ");
    assert!(!editor.book().plain_text().starts_with("0. "));
    editor.move_end(false);
    editor.paste_text(&cut);
    editor.undo();
    editor.undo();
    assert_eq!(editor.book().plain_text(), before);
    editor.redo();
    assert!(!editor.book().plain_text().starts_with("0. "));
}

#[test]
fn up_and_down_follow_typeset_lines_across_pages() {
    let mut editor = editor_with(40);
    let first = editor.book().block_ids()[0];
    editor
        .book_mut()
        .set_selection(Selection::collapsed(Position::new(first, 10)))
        .unwrap();
    editor.refresh_layout();
    editor.move_line(true, false);
    let (block, offset) = caret(&editor);
    assert_eq!(block, 0, "the first paragraph wraps: down stays in it");
    assert!(
        offset > 40,
        "down moved onto the second line, offset {offset}"
    );
    editor.move_line(false, false);
    let (block, offset) = caret(&editor);
    assert_eq!(block, 0);
    assert!(
        (8..=12).contains(&offset),
        "up comes back near column 10, got {offset}"
    );

    // Walk down until the caret crosses onto page 2: the view follows.
    for _ in 0..200 {
        editor.move_line(true, false);
    }
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);
    assert!(
        editor.pager().scroll() >= 1.0,
        "moving down turned the page"
    );
    assert!(editor.caret_area().is_some());
    editor.move_home(false);
    let line_start = caret(&editor);
    editor.move_home(false);
    assert_eq!(caret(&editor), line_start);
    editor.move_end(true);
    assert!(!editor.book().selection().is_collapsed());
}

#[test]
fn clicking_a_line_puts_the_caret_there() {
    let mut editor = editor_with(4);
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);
    let caret_before = editor.caret_area().unwrap();
    // Click back at the start of the page's text area: the first line.
    let first = editor.book().block_ids()[0];
    editor
        .book_mut()
        .set_selection(Selection::collapsed(Position::new(first, 0)))
        .unwrap();
    editor.paint(&mut frame);
    let top_left = editor.caret_area().unwrap();
    editor.hover(caret_before.x as f32 - 1.0, caret_before.y as f32 + 4.0);
    editor.pointer(true);
    editor.pointer(false);
    editor.paint(&mut frame);
    let after = editor.caret_area().unwrap();
    assert!(
        (after.y - caret_before.y).abs() < 2.0,
        "the click landed on the clicked line: {after:?} vs {caret_before:?} (top {top_left:?})"
    );
    assert!(
        !editor.click_at(5.0, 5.0, false),
        "the sidebar is not a page"
    );
}

#[test]
fn reopening_a_book_shows_the_page_the_caret_was_saved_on() {
    let dir = scratch("reopen-caret");
    let path = dir.join("Long.legebook");
    let mut editor = Editor::open_or_create(&path).unwrap();
    editor.paste_text(&"Typing resumes where it stopped, pages in.\n".repeat(1500));
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor.paint(&mut frame);
    let pages = editor.pager().pages();
    assert!(pages > 10, "{pages} pages");
    let target = pages / 2;
    assert!(editor.seek_page(target));
    editor.paint(&mut frame);
    editor.save_now().unwrap();

    let mut reopened = Editor::open_existing(&path).unwrap();
    assert_eq!(reopened.book().selection(), editor.book().selection());
    reopened.paint(&mut frame);
    assert_eq!(
        reopened.pager().page_top() + 1,
        target,
        "the first paint shows the caret's page"
    );
    reopened.type_text("x");
    reopened.paint(&mut frame);
    assert_eq!(reopened.pager().page_top() + 1, target);
    assert!(reopened.book().plain_text().contains("x"));

    // Ctrl+Home / Ctrl+End reach the ends of the book from anywhere.
    reopened.move_document_end(false);
    reopened.paint(&mut frame);
    assert_eq!(reopened.pager().page_top() + 1, pages);
    reopened.move_document_start(false);
    reopened.paint(&mut frame);
    // The first paragraph follows the chapter opening, on page one or two.
    assert!(
        reopened.pager().page_top() <= 1,
        "{}",
        reopened.pager().page_top()
    );
}

#[test]
fn a_new_book_saves_reopens_autosaves_and_exports() {
    let dir = scratch("files");
    let path = dir.join("Novel.legebook");
    let mut editor = Editor::open_or_create(&path).unwrap();
    assert!(editor.is_dirty(), "a new book has not been written yet");
    editor.type_text("It began in the archive.");
    editor.save_now().unwrap();
    assert!(!editor.is_dirty());
    let reopened = Editor::open_or_create(&path).unwrap();
    assert!(
        reopened
            .book()
            .plain_text()
            .contains("It began in the archive.")
    );
    assert_eq!(reopened.book().title(), "Novel");

    // Manual save remains available before the configured autosave deadline.
    editor.type_text(" Later.");
    assert!(!editor.autosave_if_due(Default::default()));
    editor.save_now().unwrap();
    assert!(!editor.is_dirty());
    assert!(editor.take_save_error().is_none());
    let reopened = Editor::open_or_create(&path).unwrap();
    assert!(reopened.book().plain_text().contains("Later."));

    let pdf = dir.join("Novel.pdf");
    editor.export_pdf_to(&pdf).unwrap();
    assert!(std::fs::read(&pdf).unwrap().starts_with(b"%PDF"));
    let md = dir.join("Novel.md");
    editor.export_markdown_to(&md).unwrap();
    assert!(
        std::fs::read_to_string(&md)
            .unwrap()
            .contains("It began in the archive.")
    );
    let idml = dir.join("Novel.idml");
    editor.export_idml_to(&idml).unwrap();
    assert!(
        docwrite_export::validate_idml_package(&std::fs::read(&idml).unwrap()).is_ok(),
        "exported IDML package is structurally valid"
    );
    let typst_dir = dir.join("Novel.typ");
    let typst_proj = editor.export_typst_to(&typst_dir).unwrap();
    assert!(typst_dir.join("manuscript.typ").is_file());
    assert!(!typst_proj.block_anchors.is_empty());
    let latex_dir = dir.join("Novel.tex");
    let latex_proj = editor.export_latex_to(&latex_dir).unwrap();
    assert!(latex_dir.join("manuscript.tex").is_file());
    assert!(!latex_proj.block_anchors.is_empty());
    assert!(
        !editor
            .validate_export(docwrite_export::ExportDestination::Latex)
            .has_errors()
    );

    // The headless CLI exports the same book.
    let cli_pdf = dir.join("cli.pdf");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_liminaldoc-writer"))
        .arg("export")
        .arg(&path)
        .arg(&cli_pdf)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(std::fs::read(&cli_pdf).unwrap().starts_with(b"%PDF"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn interrupted_swap_recovers_book_and_parked_snapshots() {
    let dir = scratch("recover");
    let path = dir.join("Novel.legebook");
    let old = dir.join(".Novel.legebook.old");
    let parked = dir.join(".Novel.legebook.snapshots");
    let mut editor = Editor::open_or_create(&path).unwrap();
    editor.type_text("A manuscript worth recovering.");
    editor.save_now().unwrap();
    editor.save_named_snapshot("before").unwrap();

    std::fs::rename(path.join("snapshots"), &parked).unwrap();
    std::fs::rename(&path, &old).unwrap();
    let output = dir.join("recovered.md");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_liminaldoc-writer"))
        .arg("export")
        .arg(&path)
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        std::fs::read_to_string(&output)
            .unwrap()
            .contains("worth recovering")
    );
    assert!(
        !path.exists(),
        "export must not replace the recovery generation"
    );
    let mut recovered = Editor::open_or_create(&path).unwrap();
    assert!(!recovered.is_dirty());
    assert!(recovered.book().plain_text().contains("worth recovering"));
    recovered.type_text(" Again.");
    recovered.save_now().unwrap();
    assert!(!old.exists());
    assert!(!parked.exists());
    assert!(path.join("snapshots/before/book.json").is_file());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn damaged_or_interrupted_paths_are_never_created_as_new_books() {
    let dir = scratch("damaged");
    let path = dir.join("Novel.legebook");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("unrecognized.txt"), "keep me").unwrap();
    assert!(Editor::open_or_create(&path).is_err());
    assert!(path.join("unrecognized.txt").is_file());
    std::fs::remove_dir_all(&path).unwrap();
    let temp = dir.join(".Novel.legebook.tmp");
    std::fs::create_dir(&temp).unwrap();
    assert!(Editor::open_or_create(&path).is_err());
    assert!(!path.exists());
    assert!(temp.exists());
    std::fs::remove_dir_all(&temp).unwrap();

    let mut book = docwrite_model::Book::new("Original");
    book.insert("Safe text").unwrap();
    book.save_bundle(&path).unwrap();
    let old = dir.join(".Novel.legebook.old");
    std::fs::rename(&path, &old).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("book.json"), "{broken").unwrap();
    // A damaged live generation falls back to the last valid one.
    let mut recovered = Editor::open_or_create(&path).unwrap();
    assert_eq!(recovered.book().plain_text(), "Safe text");
    recovered.type_text(" more");
    recovered.save_now().unwrap();
    assert!(!old.exists());
    assert!(dir.join(".Novel.legebook.damaged").exists());
    assert_eq!(
        docwrite_model::Book::load_bundle(&path)
            .unwrap()
            .plain_text(),
        "Safe text more"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn save_as_binds_new_bundle_and_refuses_to_replace_another_book() {
    let dir = scratch("save-as");
    let first = dir.join("First.legebook");
    let second = dir.join("Second.legebook");
    let mut editor = Editor::new_document("First");
    editor.type_text("First manuscript.");
    editor.save_as_bundle(&first).unwrap();
    assert_eq!(editor.bundle(), Some(first.as_path()));
    assert!(!editor.is_dirty());

    let mut other = Editor::new_document("Second");
    other.type_text("Keep this manuscript.");
    other.save_as_bundle(&second).unwrap();
    assert!(editor.save_as_bundle(&second).is_err());
    assert_eq!(editor.bundle(), Some(first.as_path()));
    assert!(
        docwrite_model::Book::load_bundle(&second)
            .unwrap()
            .plain_text()
            .contains("Keep this manuscript.")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn imported_text_saves_as_native_book_without_overwriting_source() {
    let dir = scratch("import-save");
    let source = dir.join("Article.txt");
    let bundle = dir.join("Article.legebook");
    std::fs::write(&source, "Original paragraph.").unwrap();
    let mut editor = Editor::open_document(&source).unwrap();
    assert!(editor.bundle().is_none());
    editor.type_text(" Revised.");
    editor.save_as_bundle(&bundle).unwrap();
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "Original paragraph."
    );
    assert!(
        docwrite_model::Book::load_bundle(&bundle)
            .unwrap()
            .plain_text()
            .contains("Revised.")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn home_and_end_stay_on_the_displayed_line_of_a_wrapped_paragraph() {
    let mut editor = editor_with(1);
    let first = editor.book().block_ids()[0];
    let mut frame = liminalkit_raster::WindowBuffer::new(1100, 800);
    editor
        .book_mut()
        .set_selection(Selection::collapsed(Position::new(first, 2)))
        .unwrap();
    editor.paint(&mut frame);
    let early = editor.caret_area().unwrap();
    editor.move_end(false);
    editor.paint(&mut frame);
    let late = editor.caret_area().unwrap();
    assert_eq!(late.y, early.y, "End stays on the current line");
    assert!(late.x > early.x);
    editor.move_line(true, false);
    editor.move_home(false);
    editor.paint(&mut frame);
    let second = editor.caret_area().unwrap();
    assert!(second.y > early.y + 10.0);
    assert!(
        editor.book().selection().focus.offset > 0,
        "Home stays on the wrapped line"
    );
    let start = editor.book().selection().focus;
    editor.move_end(true);
    assert_eq!(editor.book().selection().anchor, start);
    assert!(editor.book().selection().focus.offset > start.offset);
}

#[test]
fn word_deletion_replaces_selections_and_undo_restores_them() {
    let mut editor = Editor::new_document("Words");
    editor.type_text("alpha bravo\ncharlie");
    editor.delete_word(false);
    assert_eq!(editor.book().plain_text(), "alpha bravo\n");
    editor.undo();
    assert_eq!(editor.book().plain_text(), "alpha bravo\ncharlie");
    editor.move_document_start(false);
    editor.delete_word(true);
    assert_eq!(editor.book().plain_text(), " bravo\ncharlie");
    editor.undo();
    editor.move_document_start(false);
    editor.extend_right();
    editor.delete_word(true);
    assert_eq!(editor.book().plain_text(), "lpha bravo\ncharlie");
}

#[test]
fn typing_curls_quotes_and_makes_dashes_and_ellipses() {
    let mut editor = Editor::new();
    let first = editor.book().block_ids()[0];
    let len = editor.book().block_len(first).unwrap();
    editor
        .book_mut()
        .set_selection(Selection {
            anchor: Position::new(first, 0),
            focus: Position::new(first, len),
        })
        .unwrap();
    editor.type_text("");
    for key in "\"It's late--\" she said...".chars() {
        editor.type_key(&key.to_string());
    }
    assert_eq!(
        editor.book().plain_text(),
        "\u{201c}It\u{2019}s late\u{2014}\u{201d} she said\u{2026}"
    );
    editor.undo();
    assert_eq!(
        editor.book().plain_text(),
        "\u{201c}It\u{2019}s late\u{2014}\u{201d} she said..",
        "one undo gives back the periods as typed"
    );
}

#[test]
fn find_and_replace_through_the_prompts() {
    use docwrite_app::PromptKind;
    let mut editor = editor_with(3);
    editor.open_prompt(PromptKind::Find);
    editor.prompt_type("bundle");
    editor.commit_prompt();
    let first = editor.book().selection();
    assert!(!first.is_collapsed(), "the match is selected");
    assert!(editor.find_again());
    assert_ne!(editor.book().selection(), first, "find again moves on");

    editor.open_prompt(PromptKind::Replace);
    assert_eq!(
        editor.prompt().unwrap().text,
        "bundle",
        "replace starts from the search"
    );
    editor.commit_prompt();
    assert_eq!(
        editor.prompt().map(|p| p.kind),
        Some(PromptKind::ReplaceWith)
    );
    editor.prompt_type("parcel");
    editor.commit_prompt();
    let text = editor.book().plain_text();
    assert!(!text.contains("bundle"));
    // Two in each of the three paragraphs: "bundles" and "bundle carried".
    assert_eq!(text.matches("parcel").count(), 6);
    editor.undo();
    assert_eq!(editor.book().plain_text().matches("bundle").count(), 6);
}
