//! Vim-mode tests: motions, operators, text objects, registers, and the
//! mode transitions, all through the public `handle_input` path.

use super::{Editor, EditorEvent};

fn ved() -> Editor {
    let mut editor = Editor::new();
    editor.set_vim_mode(true);
    editor
}

fn submitted(editor: &mut Editor) -> Vec<String> {
    editor
        .take_events()
        .into_iter()
        .filter_map(|event| match event {
            EditorEvent::Submitted(text) => Some(text),
            _ => None,
        })
        .collect()
}

#[test]
fn vim_off_types_normally() {
    let mut e = Editor::new();
    e.handle_input("h");
    e.handle_input("i");
    assert_eq!(e.get_text(), "hi");
    assert_eq!(e.vim_mode_label(), None);
}

#[test]
fn the_mode_label_tracks_the_state_machine() {
    let mut e = ved();
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
    e.handle_input("i");
    assert_eq!(e.vim_mode_label(), Some("INSERT"));
    e.handle_input("escape");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
    e.handle_input("v");
    assert_eq!(e.vim_mode_label(), Some("VISUAL"));
    e.handle_input("escape");
    e.handle_input("V");
    assert_eq!(e.vim_mode_label(), Some("V-LINE"));
}

#[test]
fn insert_mode_types_and_escape_returns_to_normal() {
    let mut e = ved();
    e.set_text("hello");
    e.set_cursor_for_tests(0, 5);
    e.handle_input("i");
    for ch in ["!", "!"] {
        e.handle_input(ch);
    }
    assert_eq!(e.get_text(), "hello!!");
    e.handle_input("escape");
    assert_eq!(
        e.get_cursor(),
        (0, 6),
        "Esc parks the cursor on the last typed char"
    );
    e.handle_input("h");
    assert_eq!(
        e.get_cursor(),
        (0, 5),
        "normal-mode h moves instead of typing"
    );
}

#[test]
fn word_motions() {
    let mut e = ved();
    e.set_text("one two three");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("w");
    assert_eq!(e.get_cursor(), (0, 4));
    e.handle_input("w");
    assert_eq!(e.get_cursor(), (0, 8));
    e.handle_input("b");
    assert_eq!(e.get_cursor(), (0, 4));
    e.handle_input("b");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("e");
    assert_eq!(e.get_cursor(), (0, 2), "e lands on the word's last char");
    e.handle_input("e");
    assert_eq!(e.get_cursor(), (0, 6));
}

#[test]
fn word_motions_cross_lines_and_stop_on_empty_lines() {
    let mut e = ved();
    e.set_text("alpha\n\nbeta");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("w");
    assert_eq!(e.get_cursor(), (1, 0), "w stops on the empty line");
    e.handle_input("w");
    assert_eq!(e.get_cursor(), (2, 0));
    e.set_cursor_for_tests(2, 3);
    e.handle_input("b");
    assert_eq!(e.get_cursor(), (2, 0));
    e.handle_input("b");
    assert_eq!(e.get_cursor(), (1, 0));
    e.handle_input("b");
    assert_eq!(e.get_cursor(), (0, 0));
}

#[test]
fn line_motions() {
    let mut e = ved();
    e.set_text("  indented");
    e.set_cursor_for_tests(0, 5);
    e.handle_input("0");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("^");
    assert_eq!(e.get_cursor(), (0, 2), "^ lands on the first non-blank");
    e.handle_input("$");
    assert_eq!(e.get_cursor(), (0, 9), "$ lands on the last char");
}

#[test]
fn find_motions_and_repeat() {
    let mut e = ved();
    e.set_text("hello world");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("f");
    e.handle_input("o");
    assert_eq!(e.get_cursor(), (0, 4));
    e.handle_input("f");
    e.handle_input("o");
    assert_eq!(e.get_cursor(), (0, 7));
    e.handle_input(";");
    assert_eq!(e.get_cursor(), (0, 7), "no third o: the repeat stays");
    e.handle_input(",");
    assert_eq!(e.get_cursor(), (0, 4), ", reverses the direction");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("t");
    e.handle_input("o");
    assert_eq!(e.get_cursor(), (0, 3), "t lands before the char");
}

#[test]
fn counted_motions() {
    let mut e = ved();
    e.set_text("one two three four");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("3");
    e.handle_input("w");
    assert_eq!(e.get_cursor(), (0, 14));
    e.set_cursor_for_tests(0, 0);
    e.handle_input("2");
    e.handle_input("f");
    e.handle_input("e");
    assert_eq!(e.get_cursor(), (0, 11), "the second e in `three`");
}

#[test]
fn percent_jumps_to_the_matching_bracket() {
    let mut e = ved();
    e.set_text("foo(bar[baz]qux)");
    e.set_cursor_for_tests(0, 3);
    e.handle_input("%");
    assert_eq!(e.get_cursor(), (0, 15));
    e.handle_input("%");
    assert_eq!(e.get_cursor(), (0, 3));
    e.set_cursor_for_tests(0, 7);
    e.handle_input("%");
    assert_eq!(e.get_cursor(), (0, 11), "nested pairs match within");
}

#[test]
fn doc_motions() {
    let mut e = ved();
    e.set_text("alpha\nbeta\ngamma");
    e.set_cursor_for_tests(0, 2);
    e.handle_input("G");
    assert_eq!(e.get_cursor(), (2, 0));
    e.handle_input("g");
    e.handle_input("g");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("2");
    e.handle_input("g");
    e.handle_input("g");
    assert_eq!(e.get_cursor(), (1, 0));
}

#[test]
fn dw_deletes_to_the_next_word() {
    let mut e = ved();
    e.set_text("hello world");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("d");
    e.handle_input("w");
    assert_eq!(e.get_text(), "world");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("p");
    assert_eq!(
        e.get_text(),
        "whello orld",
        "p pastes after the cursor char"
    );
}

#[test]
fn dw_at_the_last_word_stays_on_the_line() {
    let mut e = ved();
    e.set_text("hello world\nnext");
    e.set_cursor_for_tests(0, 6);
    e.handle_input("d");
    e.handle_input("w");
    assert_eq!(
        e.get_lines(),
        vec!["hello ", "next"],
        "the newline survives"
    );
}

#[test]
fn dollar_delete_and_change() {
    let mut e = ved();
    e.set_text("hello world");
    e.set_cursor_for_tests(0, 5);
    e.handle_input("d");
    e.handle_input("$");
    assert_eq!(e.get_text(), "hello");
    e.set_text("keep trim");
    e.set_cursor_for_tests(0, 5);
    e.handle_input("C");
    e.handle_input("x");
    assert_eq!(e.get_text(), "keep x", "C clears to EOL and inserts");
    assert_eq!(e.vim_mode_label(), Some("INSERT"));
}

#[test]
fn linewise_dd_yanks_and_pastes() {
    let mut e = ved();
    e.set_text("one\ntwo\nthree");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("d");
    e.handle_input("d");
    assert_eq!(e.get_lines(), vec!["two", "three"]);
    e.handle_input("p");
    assert_eq!(e.get_lines(), vec!["two", "one", "three"], "p pastes below");
    e.handle_input("P");
    assert_eq!(
        e.get_lines(),
        vec!["two", "one", "one", "three"],
        "P pastes above the register line"
    );
}

#[test]
fn counted_dd_deletes_lines() {
    let mut e = ved();
    e.set_text("one\ntwo\nthree\nfour");
    e.set_cursor_for_tests(1, 0);
    e.handle_input("2");
    e.handle_input("d");
    e.handle_input("d");
    assert_eq!(e.get_lines(), vec!["one", "four"]);
}

#[test]
fn dj_deletes_through_the_next_line() {
    let mut e = ved();
    e.set_text("one\ntwo\nthree");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("d");
    e.handle_input("j");
    assert_eq!(e.get_lines(), vec!["three"]);
}

#[test]
fn ciw_changes_the_inner_word() {
    let mut e = ved();
    e.set_text("foo bar");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("c");
    e.handle_input("i");
    e.handle_input("w");
    assert_eq!(e.get_text(), " bar", "the word cleared, whitespace kept");
    assert_eq!(e.vim_mode_label(), Some("INSERT"));
    e.handle_input("z");
    assert_eq!(e.get_text(), "z bar");
}

#[test]
fn caw_includes_trailing_whitespace() {
    let mut e = ved();
    e.set_text("foo bar baz");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("d");
    e.handle_input("a");
    e.handle_input("w");
    assert_eq!(e.get_text(), "bar baz", "a-word takes the trailing space");
}

#[test]
fn ci_paren_changes_the_inner_pair() {
    let mut e = ved();
    e.set_text("call(foo, bar)");
    e.set_cursor_for_tests(0, 7);
    e.handle_input("c");
    e.handle_input("i");
    e.handle_input("(");
    assert_eq!(e.get_text(), "call()", "the inner text cleared");
    assert_eq!(e.get_cursor(), (0, 5), "the cursor sits between the pair");
    assert_eq!(e.vim_mode_label(), Some("INSERT"));
}

#[test]
fn da_bracket_includes_the_brackets() {
    let mut e = ved();
    e.set_text("x = [1, 2];");
    e.set_cursor_for_tests(0, 6);
    e.handle_input("d");
    e.handle_input("a");
    e.handle_input("[");
    assert_eq!(e.get_text(), "x = ;");
}

#[test]
fn ci_quote_changes_the_quoted_text() {
    let mut e = ved();
    e.set_text("say \"hello there\" ok");
    e.set_cursor_for_tests(0, 8);
    e.handle_input("c");
    e.handle_input("i");
    e.handle_input("\"");
    assert_eq!(e.get_text(), "say \"\" ok");
}

#[test]
fn cw_changes_like_ce() {
    let mut e = ved();
    e.set_text("foo bar");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("c");
    e.handle_input("w");
    e.handle_input("z");
    assert_eq!(e.get_text(), "z bar", "cw keeps the trailing whitespace");
}

#[test]
fn x_deletes_the_char_under_the_cursor() {
    let mut e = ved();
    e.set_text("abc");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("x");
    assert_eq!(e.get_text(), "ac");
    assert_eq!(e.get_cursor(), (0, 1), "the cursor stays on the next char");
    e.handle_input("p");
    assert_eq!(e.get_text(), "acb", "p pastes the deleted char after");
}

#[test]
fn big_o_and_o_open_lines() {
    let mut e = ved();
    e.set_text("one\ntwo");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("o");
    assert_eq!(e.get_lines(), vec!["one", "", "two"]);
    assert_eq!(e.get_cursor(), (1, 0));
    assert_eq!(e.vim_mode_label(), Some("INSERT"));
    e.handle_input("escape");
    e.handle_input("O");
    assert_eq!(
        e.get_lines(),
        vec!["one", "", "", "two"],
        "O opens above the current line"
    );
    assert_eq!(e.get_cursor(), (1, 0));
}

#[test]
fn visual_char_selects_and_deletes() {
    let mut e = ved();
    e.set_text("hello world");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("v");
    e.handle_input("l");
    e.handle_input("l");
    e.handle_input("l");
    assert_eq!(e.selection_text().as_deref(), Some("hell"));
    e.handle_input("d");
    assert_eq!(e.get_text(), "o world");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
}

#[test]
fn visual_yank_and_paste() {
    let mut e = ved();
    e.set_text("alpha beta");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("v");
    for _ in 0..4 {
        e.handle_input("l");
    }
    e.handle_input("y");
    assert_eq!(e.get_text(), "alpha beta", "yank keeps the text");
    assert_eq!(e.get_cursor(), (0, 0), "the cursor lands at the yank start");
    e.set_cursor_for_tests(0, 9);
    e.handle_input("p");
    assert_eq!(e.get_text(), "alpha betaalpha");
}

#[test]
fn visual_line_deletes_whole_lines() {
    let mut e = ved();
    e.set_text("one\ntwo\nthree");
    e.set_cursor_for_tests(1, 1);
    e.handle_input("V");
    e.handle_input("j");
    e.handle_input("d");
    assert_eq!(e.get_lines(), vec!["one"]);
}

#[test]
fn visual_iw_extends_to_the_word() {
    let mut e = ved();
    e.set_text("alpha beta");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("v");
    e.handle_input("i");
    e.handle_input("w");
    assert_eq!(e.selection_text().as_deref(), Some("alpha"));
    e.handle_input("d");
    assert_eq!(e.get_text(), " beta");
}

#[test]
fn vi_selects_in_visual_line() {
    let mut e = ved();
    e.set_text("alpha beta\ngamma");
    e.set_cursor_for_tests(0, 2);
    e.handle_input("V");
    e.handle_input("i");
    e.handle_input("w");
    assert_eq!(e.selection_text().as_deref(), Some("alpha"));
}

#[test]
fn escape_exits_visual_mode() {
    let mut e = ved();
    e.set_text("hello");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("v");
    e.handle_input("l");
    e.handle_input("escape");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
    assert!(!e.has_selection());
    assert_eq!(e.get_text(), "hello");
}

#[test]
fn undo_reverses_a_vim_delete() {
    let mut e = ved();
    e.set_text("hello world");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("d");
    e.handle_input("w");
    assert_eq!(e.get_text(), "world");
    e.handle_input("u");
    assert_eq!(e.get_text(), "hello world");
    e.handle_input("ctrl+r");
    assert_eq!(e.get_text(), "world", "ctrl+r redoes");
}

#[test]
fn enter_submits_in_normal_mode() {
    let mut e = ved();
    e.set_text("the prompt");
    e.handle_input("enter");
    assert_eq!(submitted(&mut e), vec!["the prompt"]);
    assert_eq!(e.get_text(), "");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
}

#[test]
fn vim_consumes_escape_only_outside_normal_mode() {
    let mut e = ved();
    assert!(!e.vim_consumes_escape(), "normal mode never claims Escape");
    e.handle_input("i");
    assert!(e.vim_consumes_escape());
    e.handle_input("escape");
    assert!(!e.vim_consumes_escape());
    e.handle_input("v");
    assert!(e.vim_consumes_escape());
    e.handle_input("escape");
    assert!(!e.vim_consumes_escape());
}

#[test]
fn ctrl_bracket_exits_insert_and_visual_like_escape() {
    let mut e = ved();
    e.set_text("hello");
    e.set_cursor_for_tests(0, 5);
    e.handle_input("i");
    e.handle_input("ctrl+[");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
    assert_eq!(e.get_cursor(), (0, 4), "the Esc cursor rule applies");
    e.handle_input("v");
    e.handle_input("h");
    e.handle_input("ctrl+[");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"));
    assert!(!e.has_selection());
    assert_eq!(e.get_text(), "hello");
}

#[test]
fn ctrl_bracket_closes_the_dropdown_and_stays_in_insert() {
    let mut e = ved();
    e.handle_input("i");
    for ch in ["/", "g", "o"] {
        e.handle_input(ch);
    }
    e.materialize_autocomplete();
    assert!(e.is_showing_autocomplete());
    e.handle_input("ctrl+[");
    assert_eq!(
        e.vim_mode_label(),
        Some("INSERT"),
        "the dropdown press stays in insert, like Escape"
    );
    assert!(!e.is_showing_autocomplete(), "the dropdown closed");
    e.handle_input("ctrl+[");
    assert_eq!(e.vim_mode_label(), Some("NORMAL"), "the second press exits");
}

#[test]
fn the_bang_prefix_stays_protected() {
    let mut e = ved();
    e.set_text("!echo hi");
    e.set_cursor_for_tests(0, e.line_start_col(0));
    e.handle_input("0");
    assert_eq!(e.get_cursor(), (0, 1), "0 clamps at the hidden prefix");
    e.handle_input("d");
    e.handle_input("h");
    assert_eq!(e.get_text(), "!echo hi", "dh at the prefix is a no-op");
    e.handle_input("d");
    e.handle_input("w");
    assert_eq!(e.get_text(), "!hi", "dw works from the prefix");
}

#[test]
fn replace_char() {
    let mut e = ved();
    e.set_text("abc");
    e.set_cursor_for_tests(0, 1);
    e.handle_input("r");
    e.handle_input("Z");
    assert_eq!(e.get_text(), "aZc");
    assert_eq!(e.get_cursor(), (0, 1));
}

#[test]
fn a_failed_find_is_a_noop() {
    let mut e = ved();
    e.set_text("abc");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("f");
    e.handle_input("z");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("d");
    e.handle_input("f");
    e.handle_input("z");
    assert_eq!(e.get_text(), "abc", "the failed operator deletes nothing");
}

#[test]
fn an_unknown_command_cancels_the_pending_operator() {
    let mut e = ved();
    e.set_text("ab cd");
    e.set_cursor_for_tests(0, 0);
    e.handle_input("d");
    e.handle_input("q");
    e.handle_input("w");
    assert_eq!(e.get_text(), "ab cd", "the orphaned w moved, not deleted");
    assert_eq!(e.get_cursor(), (0, 3));
}

#[test]
fn shift_insert_still_works_in_insert_mode() {
    let mut e = ved();
    e.handle_input("i");
    for ch in ["H", "i"] {
        e.handle_input(ch);
    }
    assert_eq!(e.get_text(), "Hi");
}
