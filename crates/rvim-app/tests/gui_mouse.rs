//! GUI mouse mapping: click-to-position, word/line selection and drags.
//!
//! The tests drive the same `Tui` entry points the Win32 GUI calls, then check
//! the editor state and (where useful) the highlighted cells of the next frame.

use rvim_app::Session;
use rvim_app::tui::Tui;
use rvim_core::Pos;
use rvim_editor::Mode;
use rvim_editor::maps::Key;

/// A one-window session showing `lines`, cursor at the top-left.
fn session(lines: &[&str]) -> Session {
    let mut session = Session::new();
    session
        .editor
        .replace_lines(
            0,
            1,
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap();
    session.editor.set_cursor(Pos::new(0, 0));
    session
}

/// A `Tui` that has rendered one `cols` x `rows` frame (which sets up the
/// window rectangles the pointer mapping uses).
fn tui(lines: &[&str], cols: usize, rows: usize) -> Tui {
    let mut tui = Tui::new(session(lines));
    tui.gui_grid(cols, rows);
    tui
}

fn cursor(tui: &Tui) -> Pos {
    tui.session.editor.cursor()
}

// ------------------------------------------------------------ single click

#[test]
fn single_click_maps_rows_tabs_and_wide_characters() {
    let mut tui = tui(&["alpha beta", "\tindented", "a中bcd"], 40, 8);

    assert!(tui.gui_click(0, 4, 1));
    assert_eq!(cursor(&tui), Pos::new(0, 4), "plain cell");

    // "\tindented": the tab fills cells 0..7, 'i' is cell 8 and 'd' cell 10.
    assert!(tui.gui_click(1, 5, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 0), "inside the tab");
    assert!(tui.gui_click(1, 8, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 1), "first cell after the tab");
    assert!(tui.gui_click(1, 10, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 3), "character after the tab");

    // "a中bcd": 中 covers cells 1-2, c is cell 4 (byte 5), d is cell 5 (byte 6).
    assert!(tui.gui_click(2, 2, 1));
    assert_eq!(cursor(&tui), Pos::new(2, 1), "inside the wide character");
    assert!(tui.gui_click(2, 4, 1));
    assert_eq!(cursor(&tui), Pos::new(2, 5), "after the wide character");
    let grid = tui.gui_grid(40, 8);
    assert_eq!(grid.cursor(), Some((2, 4)));
}

#[test]
fn single_click_accounts_for_horizontal_scroll() {
    // 10 columns of text: the cursor at the end forces 'left' to 10.
    let mut tui = tui(&["0123456789ABCDEFGHIJ"], 10, 6);
    tui.session.editor.set_cursor(Pos::new(0, 19));
    tui.gui_grid(10, 6);
    assert_eq!(tui.session.editor.windows.current().left, 10);

    // Pane cell 2 is absolute display cell 12 ('C').
    assert!(tui.gui_click(0, 2, 1));
    assert_eq!(cursor(&tui), Pos::new(0, 12));
    let grid = tui.gui_grid(10, 6);
    assert_eq!(grid.cursor(), Some((0, 2)));
}

#[test]
fn click_without_a_prior_frame_lays_out_the_default_grid() {
    // The GUI paints before accepting input, but the mapping also works before
    // the first frame by laying out the default 80x24 client grid on demand.
    let mut tui = Tui::new(session(&["alpha beta", "second line"]));
    assert!(tui.gui_click(0, 3, 1));
    assert_eq!(cursor(&tui), Pos::new(0, 3));
    assert!(tui.gui_click(1, 6, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 6));
}

#[test]
fn click_in_a_split_pane_focuses_it_and_moves_its_cursor() {
    let mut tui = tui(&["alpha beta", "gamma delta"], 60, 10);
    tui.session.ex("vsplit").unwrap();
    tui.gui_grid(60, 10);
    let focused = tui.session.editor.windows.current_id();
    let other = tui
        .session
        .editor
        .windows
        .ids()
        .into_iter()
        .find(|id| *id != focused)
        .unwrap();
    let rect = *tui
        .session
        .editor
        .windows
        .rects()
        .get(&other)
        .expect("split pane has a rectangle");

    // "gamma delta": cell 6 is 'd'.
    let row = rect.row + 1;
    let col = rect.col + 6;
    assert!(tui.gui_click(row, col, 1));
    assert_eq!(tui.session.editor.windows.current_id(), other);
    assert_eq!(cursor(&tui), Pos::new(1, 6));
    assert_eq!(
        tui.session.editor.windows.get(other).unwrap().cursor,
        Pos::new(1, 6)
    );
    assert_eq!(
        tui.session.editor.windows.get(focused).unwrap().cursor,
        Pos::new(0, 0),
        "the unfocused pane keeps its cursor"
    );
    let grid = tui.gui_grid(60, 10);
    assert_eq!(grid.cursor(), Some((row, col)));
}

// ------------------------------------------------- double and triple click

#[test]
fn double_click_selects_the_word_under_the_click() {
    let mut tui = tui(&["alpha beta gamma"], 40, 8);
    assert!(tui.gui_click(0, 8, 2), "click on 't' of beta");
    assert_eq!(tui.session.editor.mode, Mode::Visual);
    let visual = tui.session.editor.visual.expect("visual state");
    assert_eq!(visual.mode, Mode::Visual);
    assert_eq!(visual.anchor, Pos::new(0, 6), "anchor at the word start");
    assert_eq!(cursor(&tui), Pos::new(0, 9), "cursor at the word end");

    let grid = tui.gui_grid(40, 8);
    for col in 6..=9 {
        assert!(
            grid.cell(0, col).unwrap().style.reverse,
            "word cell {col} should be selected"
        );
    }
    assert!(!grid.cell(0, 5).unwrap().style.reverse);
    assert!(!grid.cell(0, 10).unwrap().style.reverse);
}

#[test]
fn double_click_on_whitespace_only_moves_the_cursor() {
    let mut tui = tui(&["alpha beta"], 40, 8);
    assert!(tui.gui_click(0, 5, 2));
    assert_eq!(tui.session.editor.mode, Mode::Normal);
    assert!(tui.session.editor.visual.is_none());
    assert_eq!(cursor(&tui), Pos::new(0, 5));
}

#[test]
fn double_click_past_the_end_of_the_line_only_moves_the_cursor() {
    let mut tui = tui(&["alpha"], 40, 8);
    assert!(tui.gui_click(0, 12, 2));
    assert_eq!(tui.session.editor.mode, Mode::Normal);
    assert!(tui.session.editor.visual.is_none());
    assert_eq!(
        cursor(&tui),
        Pos::new(0, 4),
        "clamped to the last character"
    );
}

#[test]
fn triple_click_selects_the_clicked_line_in_visual_line_mode() {
    let mut tui = tui(&["alpha beta", "second line"], 40, 8);
    assert!(tui.gui_click(0, 8, 3));
    assert_eq!(tui.session.editor.mode, Mode::VisualLine);
    let visual = tui.session.editor.visual.expect("visual state");
    assert_eq!(visual.mode, Mode::VisualLine);
    assert_eq!(visual.anchor, Pos::new(0, 0), "anchor at the line start");
    assert_eq!(cursor(&tui).line, 0);
    let range = rvim_normal::visual::range(&tui.session.editor).expect("visual range");
    assert!(range.linewise, "the range must be linewise");

    // The clicked line is highlighted; the next line is not.
    let grid = tui.gui_grid(40, 8);
    for col in 0..10 {
        assert!(
            grid.cell(0, col).unwrap().style.reverse,
            "line cell {col} should be selected"
        );
    }
    assert!(!grid.cell(0, 11).unwrap().style.reverse);
    assert!(!grid.cell(1, 0).unwrap().style.reverse);
}

// --------------------------------------------------------------------- drag

#[test]
fn drag_after_click_selects_characterwise_from_click_to_drag_end() {
    let mut tui = tui(&["hello world", "second line"], 40, 8);
    assert!(tui.gui_click(0, 1, 1));
    assert!(tui.gui_drag(0, 4));
    assert_eq!(tui.session.editor.mode, Mode::Visual);
    let visual = tui.session.editor.visual.expect("visual state");
    assert_eq!(visual.mode, Mode::Visual);
    assert_eq!(visual.anchor, Pos::new(0, 1));
    assert_eq!(cursor(&tui), Pos::new(0, 4));

    let grid = tui.gui_grid(40, 8);
    for col in 1..=4 {
        assert!(
            grid.cell(0, col).unwrap().style.reverse,
            "cell {col} should be selected"
        );
    }
    assert!(!grid.cell(0, 0).unwrap().style.reverse);
    assert!(!grid.cell(0, 5).unwrap().style.reverse);

    // A later move in the same drag keeps the anchor and moves the active end.
    assert!(tui.gui_drag(1, 2));
    assert_eq!(cursor(&tui), Pos::new(1, 2));
    assert_eq!(
        tui.session.editor.visual.expect("visual state").anchor,
        Pos::new(0, 1)
    );
    let grid = tui.gui_grid(40, 8);
    assert!(grid.cell(0, 1).unwrap().style.reverse);
    assert!(!grid.cell(0, 0).unwrap().style.reverse);
    assert!(grid.cell(1, 2).unwrap().style.reverse);
    assert!(!grid.cell(1, 3).unwrap().style.reverse);
}

#[test]
fn drag_without_a_click_returns_false() {
    let mut tui = tui(&["alpha beta", "second line"], 40, 8);
    assert!(!tui.gui_drag(0, 3));
    assert_eq!(tui.session.editor.mode, Mode::Normal);
    assert_eq!(cursor(&tui), Pos::new(0, 0));
}

#[test]
fn drag_crossing_into_another_pane_stays_in_the_clicked_pane() {
    let mut tui = tui(&["alpha beta", "second"], 60, 10);
    tui.session.ex("vsplit").unwrap();
    tui.gui_grid(60, 10);
    let ids = tui.session.editor.windows.ids();
    let rects = tui.session.editor.windows.rects().clone();
    let left = *ids.iter().min_by_key(|id| rects[id].col).unwrap();
    let right = *ids.iter().max_by_key(|id| rects[id].col).unwrap();
    let left_rect = rects[&left];
    let right_rect = rects[&right];

    assert!(tui.gui_click(0, left_rect.col, 1));
    assert_eq!(tui.session.editor.windows.current_id(), left);
    // Drag well inside the right pane; the drag must clamp to the clicked pane
    // and its cursor must not jump to the other window's buffer view.
    assert!(tui.gui_drag(1, right_rect.col + 5));
    assert_eq!(tui.session.editor.windows.current_id(), left);
    assert_eq!(tui.session.editor.mode, Mode::Visual);
    assert_eq!(
        tui.session.editor.visual.expect("visual state").anchor,
        Pos::new(0, 0)
    );
    // "second" is shorter than the pane, so the clamped right edge lands on
    // its last character ('d').
    assert_eq!(cursor(&tui), Pos::new(1, 5));
}

// ------------------------------------------------------- edge rows / folds

#[test]
fn click_past_the_last_line_lands_on_the_last_line() {
    let mut tui = tui(&["first", "last"], 40, 8);
    // 8 rows: 6 text rows + statusline + message row. Rows 2..5 are EOB.
    assert_eq!(tui.session.editor.windows.current().rect.text_rows(), 6);
    assert!(tui.gui_click(4, 5, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 0));
    let grid = tui.gui_grid(40, 8);
    assert_eq!(grid.cursor(), Some((1, 0)));
}

#[test]
fn click_on_a_closed_fold_row_uses_the_fold_start_line() {
    let mut tui = tui(&["one", "two", "three", "four"], 40, 8);
    tui.session.editor.add_fold(1, 2).unwrap();
    tui.gui_grid(40, 8);
    // Row 0: "one", row 1: the closed fold starting at line 1, row 2: "four".
    assert!(tui.gui_click(1, 4, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 0));
    assert!(tui.gui_click(2, 2, 1));
    assert_eq!(cursor(&tui), Pos::new(3, 2));
}

// -------------------------------------------------- gutter and tabline rows

#[test]
fn number_gutter_offsets_the_click_to_the_text_column() {
    let mut tui = tui(&["alpha", "beta", "gamma"], 40, 8);
    tui.session.ex("set number").unwrap();
    tui.gui_grid(40, 8);
    // Gutter is "1 " (2 cells); "beta" starts at cell 2.
    assert!(tui.gui_click(1, 0, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 0), "line-number click");
    assert!(tui.gui_click(1, 2, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 0), "first text cell");
    assert!(tui.gui_click(1, 5, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 3), "text cell 3 is 'a'");
    let grid = tui.gui_grid(40, 8);
    assert_eq!(grid.cursor(), Some((1, 5)));
}

#[test]
fn tabline_offsets_the_click_to_the_right_buffer_line() {
    let mut session = Session::new();
    session
        .editor
        .replace_lines(0, 1, vec!["first".to_string(), "second".to_string()])
        .unwrap();
    let mut tui = Tui::new(session);
    tui.session.ex("tabnew").unwrap();
    tui.session
        .editor
        .replace_lines(0, 1, vec!["one".to_string(), "two".to_string()])
        .unwrap();
    tui.session.editor.set_cursor(Pos::new(0, 0));
    tui.gui_grid(40, 10);
    assert!(
        tui.session.editor.opt_str("guioptions", "").contains('e'),
        "default guioptions keep the tabline"
    );

    // Row 0 is the tabline, so client row 2 is the second buffer line.
    assert!(!tui.gui_click(0, 3, 1), "the tabline row is not a pane");
    assert_eq!(cursor(&tui), Pos::new(0, 0));

    assert!(tui.gui_click(2, 2, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 2), "'o' of 'two'");
    let grid = tui.gui_grid(40, 10);
    assert_eq!(grid.cursor(), Some((2, 2)));

    // Hiding the tabline (guioptions -= e) reclaims row 0 for the panes.
    tui.session.ex("set go-=e").unwrap();
    tui.gui_grid(40, 10);
    assert!(tui.gui_click(1, 2, 1));
    assert_eq!(cursor(&tui), Pos::new(1, 2));
}

// ----------------------------------------------------------- insert mode

#[test]
fn single_click_in_insert_mode_keeps_insert_mode_and_allows_end_of_line() {
    let mut tui = tui(&["abc"], 40, 8);
    tui.feed_key(Key::Char('i')).unwrap();
    assert_eq!(tui.session.editor.mode, Mode::Insert);

    // Clicking past the text in Insert mode puts the cursor after 'c'.
    assert!(tui.gui_click(0, 10, 1));
    assert_eq!(tui.session.editor.mode, Mode::Insert);
    assert_eq!(cursor(&tui), Pos::new(0, 3));

    // Clicking on 'b' puts the cursor before it.
    assert!(tui.gui_click(0, 1, 1));
    assert_eq!(tui.session.editor.mode, Mode::Insert);
    assert_eq!(cursor(&tui), Pos::new(0, 1));
}
