//! Vim modal editing for the input editor (opt-in through the `vimMode`
//! setting; default off, so the default editor behavior is unchanged).
//!
//! The state machine rides on the editor buffer: normal, insert, and visual
//! modes share the editor's own cursor, undo stack, selection rendering, and
//! edit primitives. Normal-mode motions land the cursor ON a character (vim
//! semantics) while the editor cursor is an insertion point, so every
//! normal-mode exit point clamps through [`Editor::vim_clamp_cursor`].
//! Visual mode keeps the true cursor in [`VimState::visual_cursor`] and
//! mirrors the selection onto the editor's selection anchor, so rendering
//! and the session-level selection consumers see it.
//!
//! SANCTIONED DIVERGENCE from TS (vim mode is a Rust-only feature): the TS
//! editor has no vim mode; the setting defaults to false, so the default
//! behavior matches TS exactly.

use super::decode_printable;
use super::text_utils::{char_at, char_prefix, char_suffix, split_at_char};
use super::{is_atomic_marker, Editor, EditorEvent};
use crate::width::is_whitespace_char;

/// The editor mode while vim mode is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimMode {
    Normal,
    Insert,
    VisualChar,
    VisualLine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Delete,
    Change,
    Yank,
}

/// A pending `f`/`F`/`t`/`T` target (`;`/`,` replay it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FindSpec {
    ch: char,
    forward: bool,
    till: bool,
}

/// A text-object name (`iw`, `a(`, `i"` ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VimObject {
    Word {
        around: bool,
        big: bool,
    },
    Pair {
        open: char,
        close: char,
        around: bool,
    },
    Quote {
        q: char,
        around: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VimMotion {
    Left,
    Right,
    Down,
    Up,
    WordForward { big: bool },
    WordBack { big: bool },
    WordEnd { big: bool },
    LineStart,
    FirstNonBlank,
    LineEnd,
    Percent,
    DocStart,
    DocEnd,
}

/// The vim state machine riding on the editor buffer.
#[derive(Debug, Clone)]
pub struct VimState {
    mode: VimMode,
    /// Digits typed before the operator (`3dw`).
    count: Option<usize>,
    /// A pending operator (`d`/`c`/`y`) awaiting a motion or doubled key.
    op: Option<Operator>,
    /// Digits typed after the operator (`d3w`); multiplies with `count`.
    op_count: Option<usize>,
    /// A pending `f`/`F`/`t`/`T`: the operator it belongs to, direction, till.
    find: Option<(Option<Operator>, bool, bool)>,
    /// A pending text-object name: the operator (`None` in visual mode) and
    /// whether the object is `a` (around) rather than `i` (inner).
    object: Option<(Option<Operator>, bool)>,
    /// A pending `g` (`gg`).
    g_pending: bool,
    /// A pending `r` (replace char).
    r_pending: bool,
    /// The last find spec, for `;` and `,`.
    last_find: Option<FindSpec>,
    /// The unnamed register: pasted lines and whether the register is
    /// linewise.
    register: Option<(Vec<String>, bool)>,
    /// The visual-mode anchor: the charwise anchor insertion point, or the
    /// anchor line for linewise.
    char_anchor: Option<(usize, usize)>,
    vline_anchor: Option<usize>,
    /// The true cursor while a visual mode is active (the editor cursor
    /// mirrors the inclusive selection end instead).
    visual_cursor: (usize, usize),
}

impl VimState {
    fn new() -> Self {
        Self {
            mode: VimMode::Normal,
            count: None,
            op: None,
            op_count: None,
            find: None,
            object: None,
            g_pending: false,
            r_pending: false,
            last_find: None,
            register: None,
            char_anchor: None,
            vline_anchor: None,
            visual_cursor: (0, 0),
        }
    }

    /// Drop every pending state (counts, operators, waits).
    fn reset_pending(&mut self) {
        self.count = None;
        self.op = None;
        self.op_count = None;
        self.find = None;
        self.object = None;
        self.g_pending = false;
        self.r_pending = false;
    }
}

/// Vim word classes: whitespace, word characters (alnum + `_`), punctuation.
fn vim_char_class(c: char) -> u8 {
    if is_whitespace_char(c) {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// The class a motion treats a char as: `big` folds word and punctuation
/// into one non-blank class.
fn vim_effective_class(c: char, big: bool) -> u8 {
    if big {
        u8::from(!is_whitespace_char(c))
    } else {
        vim_char_class(c)
    }
}

impl Editor {
    /// Enable or disable vim modal editing. Enabling starts in normal mode;
    /// disabling drops the state machine entirely (plain editor behavior).
    pub fn set_vim_mode(&mut self, enabled: bool) {
        if enabled {
            if self.vim.is_none() {
                let mut state = VimState::new();
                state.visual_cursor = self.get_cursor();
                self.vim = Some(state);
            }
        } else {
            self.vim = None;
        }
    }

    /// The mode badge text when vim mode is on (`None` when off).
    #[must_use]
    pub fn vim_mode_label(&self) -> Option<&'static str> {
        let vim = self.vim.as_ref()?;
        Some(match vim.mode {
            VimMode::Normal => "NORMAL",
            VimMode::Insert => "INSERT",
            VimMode::VisualChar => "VISUAL",
            VimMode::VisualLine => "V-LINE",
        })
    }

    /// Whether an Escape press belongs to vim (insert/visual exit) instead
    /// of the session's interrupt ladder. Normal mode never claims it.
    #[must_use]
    pub fn vim_consumes_escape(&self) -> bool {
        let Some(vim) = self.vim.as_ref() else {
            return false;
        };
        vim.mode != VimMode::Normal
            && !self.is_showing_autocomplete()
            && !self.has_pending_autocomplete()
    }

    /// Handle one key while vim mode is on. `true` when the key is consumed
    /// by the vim state machine; `false` hands it to the editor's own
    /// handling (insert mode passes everything through but Escape).
    pub(crate) fn vim_handle_key(&mut self, input: &str) -> bool {
        let Some(mode) = self.vim.as_ref().map(|vim| vim.mode) else {
            return false;
        };
        match mode {
            VimMode::Insert => self.vim_insert_key(input),
            VimMode::Normal => {
                self.vim_normal_key(input);
                true
            }
            VimMode::VisualChar | VimMode::VisualLine => {
                self.vim_visual_key(input);
                true
            }
        }
    }

    // ------------------------------------------------------------------
    // Insert mode

    fn vim_insert_key(&mut self, input: &str) -> bool {
        // `ctrl+[` is vim's Escape alias: it exits insert mode without the
        // session's Escape ladder (an agent interrupt) ever seeing it. With
        // the completion dropdown open it closes the menu instead, exactly
        // like the session's Escape arm.
        if input == "ctrl+[" {
            if self.is_showing_autocomplete() || self.has_pending_autocomplete() {
                self.cancel_autocomplete();
                return true;
            }
            self.vim_exit_insert();
            return true;
        }
        if input != "escape" || self.is_showing_autocomplete() || self.has_pending_autocomplete() {
            return false;
        }
        self.vim_exit_insert();
        true
    }

    fn vim_exit_insert(&mut self) {
        let Some(vim) = self.vim.as_mut() else {
            return;
        };
        vim.mode = VimMode::Normal;
        vim.reset_pending();
        let line_start = self.line_start_col(self.cursor_line);
        self.set_cursor_col(self.cursor_col.saturating_sub(1).max(line_start));
        self.last_action = None;
        self.vim_clamp_cursor();
    }

    /// Enter insert mode at the current cursor.
    fn vim_enter_insert(&mut self) {
        let Some(vim) = self.vim.as_mut() else {
            return;
        };
        vim.mode = VimMode::Insert;
        vim.reset_pending();
        vim.char_anchor = None;
        vim.vline_anchor = None;
        self.clear_selection();
        self.last_action = None;
    }

    // ------------------------------------------------------------------
    // Normal mode dispatch

    fn vim_normal_key(&mut self, input: &str) {
        match input {
            "escape" | "ctrl+[" => self.vim_cancel_pending(),
            "backspace" | "left" => {
                self.vim_dispatch_motion(VimMotion::Left, self.vim_pending_count());
            }
            "delete" => {
                self.vim_x();
                self.vim_after_action();
            }
            "right" | "space" => {
                self.vim_dispatch_motion(VimMotion::Right, self.vim_pending_count());
            }
            "up" => self.vim_dispatch_motion(VimMotion::Up, self.vim_pending_count()),
            "down" => self.vim_dispatch_motion(VimMotion::Down, self.vim_pending_count()),
            "home" => self.vim_dispatch_motion(VimMotion::LineStart, self.vim_pending_count()),
            "end" => self.vim_dispatch_motion(VimMotion::LineEnd, self.vim_pending_count()),
            "ctrl+r" => {
                self.vim_cancel_pending();
                self.redo();
                self.vim_clamp_cursor();
            }
            _ => {
                if self.kb_matches(input, "tui.input.submit") {
                    self.vim_submit();
                    return;
                }
                if self.kb_matches(input, "tui.input.newLine") {
                    self.vim_cancel_pending();
                    self.add_new_line();
                    return;
                }
                if let Some(printable) = decode_printable(input) {
                    if let Some(ch) = printable.chars().next() {
                        self.vim_normal_char(ch);
                    }
                }
                // Unmatched control keys are consumed in normal mode.
            }
        }
    }

    fn vim_normal_char(&mut self, ch: char) {
        // Counts: 1-9 starts one, 0 continues an open count (bare `0` is the
        // line-start motion).
        if ch.is_ascii_digit() && (ch != '0' || self.vim_pending_count_raw().is_some()) {
            let digit = usize::from(ch as u8 - b'0');
            let Some(vim) = self.vim.as_mut() else {
                return;
            };
            if vim.op.is_some() || vim.find.is_some() || vim.object.is_some() {
                vim.op_count = Some(vim.op_count.map_or(digit, |c| c * 10 + digit));
            } else {
                vim.count = Some(vim.count.map_or(digit, |c| c * 10 + digit));
            }
            return;
        }
        // A pending `r` consumes the next char as the replacement.
        if self.vim.as_ref().is_some_and(|vim| vim.r_pending) {
            if let Some(vim) = self.vim.as_mut() {
                vim.r_pending = false;
            }
            self.vim_replace_char(ch);
            self.vim_after_action();
            return;
        }
        // A pending `f`/`F`/`t`/`T` consumes the next char as the target.
        if let Some((op, forward, till)) = self.vim.as_mut().and_then(|vim| vim.find.take()) {
            let spec = FindSpec { ch, forward, till };
            if let Some(vim) = self.vim.as_mut() {
                vim.last_find = Some(spec);
            }
            self.vim_perform_find(op, spec);
            return;
        }
        // A pending `g` pairs with `g` (gg).
        if self.vim.as_ref().is_some_and(|vim| vim.g_pending) {
            if let Some(vim) = self.vim.as_mut() {
                vim.g_pending = false;
            }
            match ch {
                'g' => self.vim_dispatch_motion(VimMotion::DocStart, self.vim_pending_count()),
                _ => self.vim_cancel_pending(),
            }
            return;
        }
        // A pending text-object name consumes the object char.
        if let Some((op, around)) = self.vim.as_mut().and_then(|vim| vim.object.take()) {
            match VimObject::from_char(ch, around) {
                Some(object) => self.vim_apply_object(op, object),
                None => self.vim_cancel_pending(),
            }
            return;
        }
        // An operator pending: the doubled key is linewise, `i`/`a` start a
        // text object, `j`/`k`/`G` are linewise motions.
        if let Some(op) = self.vim_op() {
            match ch {
                'd' | 'c' | 'y' => {
                    if let Some(vim) = self.vim.as_mut() {
                        vim.op = None;
                    }
                    let target =
                        (self.cursor_line + self.vim_pending_count() - 1).min(self.lines.len() - 1);
                    self.vim_apply_linewise(op, target);
                    self.vim_after_action();
                    return;
                }
                'i' => {
                    if let Some(vim) = self.vim.as_mut() {
                        vim.object = Some((Some(op), false));
                    }
                    return;
                }
                'a' => {
                    if let Some(vim) = self.vim.as_mut() {
                        vim.object = Some((Some(op), true));
                    }
                    return;
                }
                _ => {}
            }
        }
        let motion = match ch {
            'h' => Some(VimMotion::Left),
            'l' => Some(VimMotion::Right),
            'j' => Some(VimMotion::Down),
            'k' => Some(VimMotion::Up),
            'w' => Some(VimMotion::WordForward { big: false }),
            'W' => Some(VimMotion::WordForward { big: true }),
            'b' => Some(VimMotion::WordBack { big: false }),
            'B' => Some(VimMotion::WordBack { big: true }),
            'e' => Some(VimMotion::WordEnd { big: false }),
            'E' => Some(VimMotion::WordEnd { big: true }),
            '0' => Some(VimMotion::LineStart),
            '^' => Some(VimMotion::FirstNonBlank),
            '$' => Some(VimMotion::LineEnd),
            '%' => Some(VimMotion::Percent),
            'G' => Some(VimMotion::DocEnd),
            'f' => {
                self.vim_start_find(false, false);
                None
            }
            'F' => {
                self.vim_start_find(true, false);
                None
            }
            't' => {
                self.vim_start_find(false, true);
                None
            }
            'T' => {
                self.vim_start_find(true, true);
                None
            }
            ';' | ',' => {
                if let Some(mut spec) = self.vim.as_ref().and_then(|vim| vim.last_find) {
                    if ch == ',' {
                        spec.forward = !spec.forward;
                        if let Some(vim) = self.vim.as_mut() {
                            vim.last_find = Some(spec);
                        }
                    }
                    self.vim_perform_find(self.vim_op(), spec);
                } else {
                    self.vim_cancel_pending();
                }
                None
            }
            'd' => {
                self.vim_set_op(Operator::Delete);
                None
            }
            'c' => {
                self.vim_set_op(Operator::Change);
                None
            }
            'y' => {
                self.vim_set_op(Operator::Yank);
                None
            }
            'i' => {
                self.vim_enter_insert();
                None
            }
            'I' => {
                let line = self.cursor_line;
                let col = self
                    .vim_first_non_blank(line)
                    .unwrap_or_else(|| self.line_start_col(line));
                self.set_cursor_col(col);
                self.vim_enter_insert();
                None
            }
            'a' => {
                let len = self.lines[self.cursor_line].chars().count();
                if self.cursor_col < len {
                    self.set_cursor_col(self.cursor_col + 1);
                }
                self.vim_enter_insert();
                None
            }
            'A' => {
                let len = self.lines[self.cursor_line].chars().count();
                self.set_cursor_col(len);
                self.vim_enter_insert();
                None
            }
            'o' => {
                self.push_undo_snapshot();
                self.history_index = -1;
                self.last_action = None;
                self.lines.insert(self.cursor_line + 1, String::new());
                self.cursor_line += 1;
                self.set_cursor_col(0);
                self.emit(EditorEvent::Changed(self.get_text()));
                self.vim_enter_insert();
                None
            }
            'O' => {
                self.push_undo_snapshot();
                self.history_index = -1;
                self.last_action = None;
                self.lines.insert(self.cursor_line, String::new());
                self.set_cursor_col(0);
                self.emit(EditorEvent::Changed(self.get_text()));
                self.vim_enter_insert();
                None
            }
            'v' => {
                self.vim_enter_visual(VimMode::VisualChar);
                None
            }
            'V' => {
                self.vim_enter_visual(VimMode::VisualLine);
                None
            }
            'x' => {
                self.vim_x();
                self.vim_after_action();
                None
            }
            'X' => {
                self.vim_x_before();
                self.vim_after_action();
                None
            }
            's' => {
                self.vim_x();
                self.vim_enter_insert();
                None
            }
            'S' => {
                let target =
                    (self.cursor_line + self.vim_pending_count() - 1).min(self.lines.len() - 1);
                self.vim_apply_linewise(Operator::Change, target);
                self.vim_after_action();
                None
            }
            'D' => {
                self.vim_apply_char_operator(Operator::Delete, VimMotion::LineEnd, 1);
                self.vim_after_action();
                None
            }
            'C' => {
                self.vim_apply_char_operator(Operator::Change, VimMotion::LineEnd, 1);
                self.vim_after_action();
                None
            }
            'Y' => {
                let target =
                    (self.cursor_line + self.vim_pending_count() - 1).min(self.lines.len() - 1);
                self.vim_apply_linewise(Operator::Yank, target);
                self.vim_after_action();
                None
            }
            'p' => {
                self.vim_paste(true);
                None
            }
            'P' => {
                self.vim_paste(false);
                None
            }
            'u' => {
                self.vim_cancel_pending();
                self.undo();
                self.vim_clamp_cursor();
                None
            }
            'r' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.r_pending = true;
                }
                None
            }
            'g' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.g_pending = true;
                }
                None
            }
            // An unknown command cancels any pending state.
            _ => {
                self.vim_cancel_pending();
                None
            }
        };
        if let Some(motion) = motion {
            self.vim_dispatch_motion(motion, self.vim_pending_count());
        }
    }

    fn vim_start_find(&mut self, backward: bool, till: bool) {
        let op = self.vim_op();
        if let Some(vim) = self.vim.as_mut() {
            vim.find = Some((op, !backward, till));
            vim.op = None;
        }
    }

    fn vim_op(&self) -> Option<Operator> {
        self.vim.as_ref().and_then(|vim| vim.op)
    }

    fn vim_set_op(&mut self, op: Operator) {
        if let Some(vim) = self.vim.as_mut() {
            // A second operator key while one is pending re-arms (vim beeps;
            // the editor keeps the newest).
            vim.op = Some(op);
        }
    }

    /// The raw pre-operator count digits (`None` when none typed).
    fn vim_pending_count_raw(&self) -> Option<usize> {
        self.vim.as_ref().and_then(|vim| vim.count)
    }

    /// The effective count: pre-operator and post-operator digits multiply.
    fn vim_pending_count(&self) -> usize {
        let Some(vim) = self.vim.as_ref() else {
            return 1;
        };
        vim.count.unwrap_or(1) * vim.op_count.unwrap_or(1)
    }

    fn vim_cancel_pending(&mut self) {
        if let Some(vim) = self.vim.as_mut() {
            vim.reset_pending();
        }
    }

    /// An action completed: drop the pending state (the count went with it).
    fn vim_after_action(&mut self) {
        self.vim_cancel_pending();
    }

    // ------------------------------------------------------------------
    // Motions

    /// Run one motion in normal mode: as a cursor move, or as the motion
    /// side of a pending operator.
    fn vim_dispatch_motion(&mut self, motion: VimMotion, count: usize) {
        match self.vim_op() {
            None => self.vim_move(motion, count),
            Some(op) => self.vim_operator_motion(op, motion, count),
        }
        self.vim_after_action();
    }

    fn vim_move(&mut self, motion: VimMotion, count: usize) {
        match motion {
            VimMotion::Down => self.move_cursor(count as isize, 0),
            VimMotion::Up => self.move_cursor(-(count as isize), 0),
            VimMotion::DocStart => {
                let line = (count.max(1) - 1).min(self.lines.len() - 1);
                self.cursor_line = line;
                self.set_cursor_col(
                    self.vim_first_non_blank(line)
                        .unwrap_or_else(|| self.line_start_col(line)),
                );
            }
            VimMotion::DocEnd => {
                let line = self.lines.len() - 1;
                self.cursor_line = line;
                self.set_cursor_col(
                    self.vim_first_non_blank(line)
                        .unwrap_or_else(|| self.line_start_col(line)),
                );
            }
            VimMotion::Percent => {
                // The cursor lands ON the matched bracket in both directions
                // (the operator target is direction-dependent instead).
                let (l, c) = (self.cursor_line, self.cursor_col);
                if let Some((tl, tc)) = self.vim_percent_target(l, c) {
                    let col = if tc > c { tc - 1 } else { tc };
                    self.cursor_line = tl;
                    self.set_cursor_col(col);
                }
            }
            _ => {
                let (l, c) = (self.cursor_line, self.cursor_col);
                if let Some((tl, tc)) = self.vim_char_motion_target(motion, l, c, count) {
                    // Inclusive motions resolve to the insertion point after
                    // their char; the cursor lands ON it.
                    let col = match motion {
                        VimMotion::WordEnd { .. } | VimMotion::LineEnd => tc.saturating_sub(1),
                        _ => tc,
                    };
                    self.cursor_line = tl;
                    self.set_cursor_col(col);
                }
            }
        }
        self.vim_clamp_cursor();
    }

    /// Apply `count` repetitions of a charwise motion; `None` when the
    /// motion cannot move (the operator then no-ops).
    fn vim_char_motion_target(
        &self,
        motion: VimMotion,
        line: usize,
        col: usize,
        count: usize,
    ) -> Option<(usize, usize)> {
        let mut pos = (line, col);
        for _ in 0..count.max(1) {
            let Some(next) = self.vim_char_motion_once(motion, pos.0, pos.1) else {
                break;
            };
            if next == pos {
                break;
            }
            pos = next;
        }
        (pos != (line, col)).then_some(pos)
    }

    fn vim_char_motion_once(
        &self,
        motion: VimMotion,
        line: usize,
        col: usize,
    ) -> Option<(usize, usize)> {
        let line_len = self.lines[line].chars().count();
        match motion {
            VimMotion::Left => {
                let start = self.line_start_col(line);
                (col > start).then(|| (line, col - 1))
            }
            VimMotion::Right => (col < line_len).then(|| (line, col + 1)),
            VimMotion::WordForward { big } => Some(self.vim_word_forward(line, col, big)),
            VimMotion::WordBack { big } => Some(self.vim_word_back(line, col, big)),
            VimMotion::WordEnd { big } => self.vim_word_end(line, col, big),
            VimMotion::LineStart => Some((line, self.line_start_col(line))),
            VimMotion::FirstNonBlank => {
                let start = self.line_start_col(line);
                let col = self
                    .vim_first_non_blank(line)
                    .unwrap_or_else(|| line_len.max(start).saturating_sub(1).max(start));
                Some((line, col))
            }
            VimMotion::LineEnd => Some((line, line_len)),
            VimMotion::Percent => self.vim_percent_target(line, col),
            VimMotion::Down | VimMotion::Up | VimMotion::DocStart | VimMotion::DocEnd => None,
        }
    }

    /// Vim `w`/`W`: the start of the next word (an empty line counts as a
    /// word; the buffer end clamps to the last line's end).
    fn vim_word_forward(&self, mut line: usize, mut col: usize, big: bool) -> (usize, usize) {
        let last = self.lines.len() - 1;
        // The cursor's own run is skipped only on the starting line; a line
        // the motion arrives at starts fresh at column 0.
        let mut first = true;
        loop {
            let line_len = self.lines[line].chars().count();
            if !first && line_len == 0 {
                return (line, 0);
            }
            if col < line_len {
                if first {
                    first = false;
                    let class = vim_effective_class(
                        char_at(&self.lines[line], col).unwrap_or_default(),
                        big,
                    );
                    if class != 0 {
                        while col < line_len {
                            let ch = char_at(&self.lines[line], col).unwrap_or_default();
                            if vim_effective_class(ch, big) != class {
                                break;
                            }
                            col += 1;
                        }
                    }
                }
                while col < line_len
                    && is_whitespace_char(char_at(&self.lines[line], col).unwrap_or_default())
                {
                    col += 1;
                }
                if col < line_len {
                    return (line, col);
                }
            } else {
                first = false;
            }
            if line == last {
                return (line, line_len);
            }
            line += 1;
            col = 0;
        }
    }

    /// Vim `b`/`B`: the start of the previous word (an empty line counts).
    fn vim_word_back(&self, mut line: usize, mut col: usize, big: bool) -> (usize, usize) {
        let mut first = true;
        loop {
            let start = self.line_start_col(line);
            let line_len = self.lines[line].chars().count();
            if !first && line_len == 0 {
                return (line, 0);
            }
            first = false;
            while col > start
                && is_whitespace_char(char_at(&self.lines[line], col - 1).unwrap_or_default())
            {
                col -= 1;
            }
            if col > start {
                let class = vim_effective_class(
                    char_at(&self.lines[line], col - 1).unwrap_or_default(),
                    big,
                );
                while col > start {
                    let ch = char_at(&self.lines[line], col - 1).unwrap_or_default();
                    if vim_effective_class(ch, big) != class {
                        break;
                    }
                    col -= 1;
                }
                return (line, col);
            }
            if line == 0 {
                return (0, self.line_start_col(0));
            }
            line -= 1;
            col = self.lines[line].chars().count();
        }
    }

    /// Vim `e`/`E`: the insertion point after the last char of the current
    /// or next word run; `None` at the buffer end.
    fn vim_word_end(&self, line: usize, col: usize, big: bool) -> Option<(usize, usize)> {
        let line_len = self.lines[line].chars().count();
        // On a run's last char already, the motion continues to the NEXT run.
        let on_run_end = col < line_len
            && !is_whitespace_char(char_at(&self.lines[line], col).unwrap_or_default())
            && (col + 1 >= line_len
                || vim_effective_class(
                    char_at(&self.lines[line], col + 1).unwrap_or_default(),
                    big,
                ) != vim_effective_class(
                    char_at(&self.lines[line], col).unwrap_or_default(),
                    big,
                ));
        let (mut line, mut col) = if on_run_end {
            if col + 1 < line_len {
                (line, col + 1)
            } else if line < self.lines.len() - 1 {
                (line + 1, 0)
            } else {
                return None;
            }
        } else {
            (line, col)
        };
        loop {
            let line_len = self.lines[line].chars().count();
            while col < line_len
                && is_whitespace_char(char_at(&self.lines[line], col).unwrap_or_default())
            {
                col += 1;
            }
            if col < line_len {
                let class =
                    vim_effective_class(char_at(&self.lines[line], col).unwrap_or_default(), big);
                while col + 1 < line_len {
                    let ch = char_at(&self.lines[line], col + 1).unwrap_or_default();
                    if vim_effective_class(ch, big) != class {
                        break;
                    }
                    col += 1;
                }
                return Some((line, col + 1));
            }
            if line == self.lines.len() - 1 {
                return None;
            }
            line += 1;
            col = 0;
        }
    }

    /// Vim `%`: the matching bracket. On a bracket the match goes in the
    /// matching direction; otherwise the next bracket in the buffer is
    /// scanned for. Returns the exclusive insertion-point target.
    fn vim_percent_target(&self, line: usize, col: usize) -> Option<(usize, usize)> {
        const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];
        let pair_of = |ch: char| {
            PAIRS
                .iter()
                .copied()
                .find(|&(open, close)| ch == open || ch == close)
        };
        let mut pos = Some((line, col));
        while let Some((pl, pc)) = pos {
            if let Some(ch) = char_at(&self.lines[pl], pc) {
                if let Some((open, close)) = pair_of(ch) {
                    return if ch == open {
                        self.vim_match_forward(pl, pc, open, close)
                            .map(|(ml, mc)| (ml, mc + 1))
                    } else {
                        self.vim_match_backward(pl, pc, open, close)
                    };
                }
            }
            pos = self.vim_next_position(pl, pc);
        }
        None
    }

    /// The matching close bracket for the open at `(line, col)`.
    fn vim_match_forward(
        &self,
        line: usize,
        col: usize,
        open: char,
        close: char,
    ) -> Option<(usize, usize)> {
        let mut depth = 0usize;
        let mut pos = self.vim_next_position(line, col);
        while let Some((ml, mc)) = pos {
            match char_at(&self.lines[ml], mc) {
                Some(ch) if ch == open => depth += 1,
                Some(ch) if ch == close => {
                    if depth == 0 {
                        return Some((ml, mc));
                    }
                    depth -= 1;
                }
                _ => {}
            }
            pos = self.vim_next_position(ml, mc);
        }
        None
    }

    /// The matching open bracket for the close at `(line, col)`.
    fn vim_match_backward(
        &self,
        line: usize,
        col: usize,
        open: char,
        close: char,
    ) -> Option<(usize, usize)> {
        let mut depth = 0isize;
        let mut pos = self.vim_prev_position(line, col);
        while let Some((ml, mc)) = pos {
            match char_at(&self.lines[ml], mc) {
                Some(ch) if ch == close => depth += 1,
                Some(ch) if ch == open => {
                    if depth == 0 {
                        return Some((ml, mc));
                    }
                    depth -= 1;
                }
                _ => {}
            }
            pos = self.vim_prev_position(ml, mc);
        }
        None
    }

    /// The first non-whitespace column at or after the hidden prefix.
    fn vim_first_non_blank(&self, line: usize) -> Option<usize> {
        let start = self.line_start_col(line);
        let chars: Vec<char> = self.lines[line].chars().collect();
        (start..chars.len()).find(|&i| !is_whitespace_char(chars[i]))
    }

    /// The raw matched char index for a find spec on one line (`None` when
    /// the char does not occur in the search direction).
    fn vim_find_char(&self, spec: FindSpec, line: usize, col: usize) -> Option<usize> {
        let chars: Vec<char> = self.lines[line].chars().collect();
        if spec.forward {
            ((col + 1)..chars.len()).find(|&i| chars[i] == spec.ch)
        } else {
            (0..col.min(chars.len()))
                .rev()
                .find(|&i| chars[i] == spec.ch)
        }
    }

    // ------------------------------------------------------------------
    // Operators

    /// Run a motion as the motion side of a pending operator.
    fn vim_operator_motion(&mut self, op: Operator, motion: VimMotion, count: usize) {
        match motion {
            VimMotion::Down => {
                let target = (self.cursor_line + count).min(self.lines.len() - 1);
                self.vim_apply_linewise(op, target);
            }
            VimMotion::Up => {
                let target = self.cursor_line.saturating_sub(count);
                self.vim_apply_linewise(op, target);
            }
            VimMotion::DocEnd => self.vim_apply_linewise(op, self.lines.len() - 1),
            VimMotion::DocStart => self.vim_apply_linewise(op, 0),
            VimMotion::WordForward { big } => {
                // `cw`/`cW` on a word acts like `ce` (vim's special case);
                // on whitespace it deletes the whitespace like `dw`.
                let on_word = char_at(&self.lines[self.cursor_line], self.cursor_col)
                    .is_some_and(|ch| !is_whitespace_char(ch));
                let effective = if op == Operator::Change && on_word {
                    VimMotion::WordEnd { big }
                } else {
                    motion
                };
                self.vim_apply_char_operator(op, effective, count);
            }
            _ => self.vim_apply_char_operator(op, motion, count),
        }
    }

    /// Apply an operator over a charwise motion range. `dw` never crosses
    /// the line end: a target on a later line clamps to this line's end.
    fn vim_apply_char_operator(&mut self, op: Operator, motion: VimMotion, count: usize) {
        let (cl, cc) = (self.cursor_line, self.cursor_col);
        let Some((tl, tc)) = self.vim_char_motion_target(motion, cl, cc, count) else {
            return;
        };
        let target = if tl > cl && matches!(motion, VimMotion::WordForward { .. }) {
            (cl, self.lines[cl].chars().count())
        } else {
            (tl, tc)
        };
        if target == (cl, cc) {
            return;
        }
        let (start, end) = if target > (cl, cc) {
            ((cl, cc), target)
        } else {
            (target, (cl, cc))
        };
        self.vim_operate_on_range(op, start, end);
    }

    /// Apply an operator over an ordered half-open insertion-point range.
    fn vim_operate_on_range(&mut self, op: Operator, start: (usize, usize), end: (usize, usize)) {
        match op {
            Operator::Delete | Operator::Change => {
                self.push_undo_snapshot();
                self.history_index = -1;
                self.last_action = None;
                let text = self.vim_extract_range(start, end);
                self.vim_set_register(text, false);
                self.emit(EditorEvent::Changed(self.get_text()));
                self.refresh_autocomplete_after_edit(true);
                if op == Operator::Change {
                    // The insertion point stays at the range start (an EOL
                    // change appends there); only Delete clamps back onto a
                    // character.
                    self.vim_enter_insert();
                } else {
                    self.vim_clamp_cursor();
                }
            }
            Operator::Yank => {
                let text = self.vim_register_from_range(start, end);
                self.vim_set_register(text, false);
                self.cursor_line = start.0;
                self.set_cursor_col(start.1);
                self.vim_clamp_cursor();
            }
        }
    }

    /// Apply an operator linewise from the cursor line through `target_line`.
    fn vim_apply_linewise(&mut self, op: Operator, target_line: usize) {
        let start = self.cursor_line.min(target_line);
        let end = self.cursor_line.max(target_line);
        match op {
            Operator::Yank => {
                let lines = self.lines[start..=end].to_vec();
                self.vim_set_register(lines, true);
                self.cursor_line = start;
                self.set_cursor_col(
                    self.vim_first_non_blank(start)
                        .unwrap_or_else(|| self.line_start_col(start)),
                );
                self.vim_clamp_cursor();
            }
            Operator::Delete => {
                self.vim_delete_lines(start, end);
                self.vim_clamp_cursor();
            }
            Operator::Change => {
                self.push_undo_snapshot();
                self.history_index = -1;
                self.last_action = None;
                let lines = self.lines[start..=end].to_vec();
                self.vim_set_register(lines, true);
                // The hidden bang prefix on line 0 survives a change.
                let prefix = if start == 0 {
                    char_prefix(&self.lines[0], self.line_start_col(0))
                } else {
                    String::new()
                };
                let prefix_len = prefix.chars().count();
                self.lines.splice(start..=end, std::iter::once(prefix));
                self.cursor_line = start;
                self.set_cursor_col(prefix_len);
                self.emit(EditorEvent::Changed(self.get_text()));
                self.refresh_autocomplete_after_edit(true);
                self.vim_enter_insert();
            }
        }
    }

    /// Delete the lines `start..=end` into the register (the caller owns
    /// the cursor reset through the clamp).
    fn vim_delete_lines(&mut self, start: usize, end: usize) {
        self.push_undo_snapshot();
        self.history_index = -1;
        self.last_action = None;
        let lines = self.lines[start..=end].to_vec();
        self.vim_set_register(lines, true);
        self.lines.drain(start..=end);
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_line = start.min(self.lines.len() - 1);
        self.set_cursor_col(
            self.vim_first_non_blank(self.cursor_line)
                .unwrap_or_else(|| self.line_start_col(self.cursor_line)),
        );
        self.emit(EditorEvent::Changed(self.get_text()));
        self.refresh_autocomplete_after_edit(true);
    }

    fn vim_set_register(&mut self, lines: Vec<String>, linewise: bool) {
        if lines.is_empty() || (lines.len() == 1 && lines[0].is_empty()) {
            return;
        }
        if let Some(vim) = self.vim.as_mut() {
            vim.register = Some((lines, linewise));
        }
    }

    /// Extract a range into the register shape and remove it from the
    /// buffer (the caller owns the undo push and the change event). The
    /// cursor lands at the range start.
    fn vim_extract_range(&mut self, start: (usize, usize), end: (usize, usize)) -> Vec<String> {
        self.selection_anchor = Some(start);
        self.cursor_line = end.0;
        self.set_cursor_col(end.1);
        let text = self.selection_text().unwrap_or_default();
        self.remove_selection();
        text.split('\n').map(str::to_string).collect()
    }

    /// Read a range into the register shape without changing the buffer.
    fn vim_register_from_range(
        &mut self,
        start: (usize, usize),
        end: (usize, usize),
    ) -> Vec<String> {
        let saved = (self.cursor_line, self.cursor_col);
        self.selection_anchor = Some(start);
        self.cursor_line = end.0;
        self.set_cursor_col(end.1);
        let text = self.selection_text().unwrap_or_default();
        self.selection_anchor = None;
        self.cursor_line = saved.0;
        self.set_cursor_col(saved.1);
        text.split('\n').map(str::to_string).collect()
    }

    /// Apply a text object: as an operator range, or as a visual-mode
    /// selection.
    fn vim_apply_object(&mut self, op: Option<Operator>, object: VimObject) {
        // In visual mode the true cursor is the visual cursor (the editor
        // cursor mirrors the inclusive selection end instead).
        let (cl, cc) = match self.vim.as_ref().map(|vim| vim.mode) {
            Some(VimMode::VisualChar | VimMode::VisualLine) => {
                self.vim.as_ref().map_or((0, 0), |vim| vim.visual_cursor)
            }
            _ => (self.cursor_line, self.cursor_col),
        };
        let Some((start, end)) = self.vim_object_range(object, cl, cc) else {
            self.vim_cancel_pending();
            return;
        };
        if let Some(op) = op {
            self.vim_operate_on_range(op, start, end);
        } else {
            // Visual mode: anchor at the object start, cursor on its
            // last char.
            if let Some(vim) = self.vim.as_mut() {
                if vim.mode == VimMode::VisualLine {
                    vim.mode = VimMode::VisualChar;
                    vim.vline_anchor = None;
                }
                vim.char_anchor = Some(start);
                vim.visual_cursor = (end.0, end.1.saturating_sub(1));
            }
            self.vim_visual_sync();
        }
        self.vim_after_action();
    }

    /// The half-open insertion-point range of a text object at `(line, col)`.
    fn vim_object_range(
        &self,
        object: VimObject,
        line: usize,
        col: usize,
    ) -> Option<((usize, usize), (usize, usize))> {
        match object {
            VimObject::Word { around, big } => self.vim_word_object(line, col, around, big),
            VimObject::Pair {
                open,
                close,
                around,
            } => self.vim_pair_object(line, col, open, close, around),
            VimObject::Quote { q, around } => self.vim_quote_object(line, col, q, around),
        }
    }

    fn vim_word_object(
        &self,
        line: usize,
        col: usize,
        around: bool,
        big: bool,
    ) -> Option<((usize, usize), (usize, usize))> {
        let line_len = self.lines[line].chars().count();
        let start = self.line_start_col(line);
        let current = char_at(&self.lines[line], col)?;
        let class = vim_effective_class(current, big);
        if class == 0 {
            return None;
        }
        let mut s = col;
        while s > start
            && char_at(&self.lines[line], s - 1)
                .is_some_and(|ch| vim_effective_class(ch, big) == class)
        {
            s -= 1;
        }
        let mut e = col + 1;
        while e < line_len
            && char_at(&self.lines[line], e).is_some_and(|ch| vim_effective_class(ch, big) == class)
        {
            e += 1;
        }
        if around {
            let mut e2 = e;
            while e2 < line_len && char_at(&self.lines[line], e2).is_some_and(is_whitespace_char) {
                e2 += 1;
            }
            if e2 > e {
                e = e2;
            } else {
                while s > start && char_at(&self.lines[line], s - 1).is_some_and(is_whitespace_char)
                {
                    s -= 1;
                }
            }
        }
        Some(((line, s), (line, e)))
    }

    fn vim_pair_object(
        &self,
        line: usize,
        col: usize,
        open: char,
        close: char,
        around: bool,
    ) -> Option<((usize, usize), (usize, usize))> {
        // The innermost pair with its open at-or-before the cursor and its
        // close at-or-after the cursor: scan backward for opens, verifying
        // each one's match reaches the cursor; fall back to the next open
        // forward.
        let mut pos = Some((line, col));
        while let Some((pl, pc)) = pos {
            if char_at(&self.lines[pl], pc) == Some(open) {
                if let Some((ml, mc)) = self.vim_match_forward(pl, pc, open, close) {
                    if (ml, mc) >= (line, col) {
                        return Some(if around {
                            ((pl, pc), (ml, mc + 1))
                        } else {
                            ((pl, pc + 1), (ml, mc))
                        });
                    }
                }
            }
            pos = self.vim_prev_position(pl, pc);
        }
        // Forward fallback: the next open and its match.
        let mut pos = self.vim_next_position(line, col);
        while let Some((pl, pc)) = pos {
            if char_at(&self.lines[pl], pc) == Some(open) {
                if let Some((ml, mc)) = self.vim_match_forward(pl, pc, open, close) {
                    return Some(if around {
                        ((pl, pc), (ml, mc + 1))
                    } else {
                        ((pl, pc + 1), (ml, mc))
                    });
                }
            }
            pos = self.vim_next_position(pl, pc);
        }
        None
    }

    fn vim_quote_object(
        &self,
        line: usize,
        col: usize,
        q: char,
        around: bool,
    ) -> Option<((usize, usize), (usize, usize))> {
        let chars: Vec<char> = self.lines[line].chars().collect();
        let positions: Vec<usize> = (0..chars.len())
            .filter(|&i| chars[i] == q && !self.is_atomic_at(line, i))
            .collect();
        let before = positions.partition_point(|&p| p < col);
        if before == 0 || before == positions.len() || before % 2 == 0 {
            return None;
        }
        let open = positions[before - 1];
        let close = positions[before];
        Some(if around {
            ((line, open), (line, close + 1))
        } else {
            ((line, open + 1), (line, close))
        })
    }

    /// One buffer position backward (the hidden prefix on line 0 is never
    /// entered); `None` at the buffer start.
    fn vim_prev_position(&self, line: usize, col: usize) -> Option<(usize, usize)> {
        let start = self.line_start_col(line);
        if col > start {
            return Some((line, col - 1));
        }
        if line == 0 {
            return None;
        }
        Some((line - 1, self.lines[line - 1].chars().count()))
    }

    /// One buffer position forward; `None` at the buffer end.
    fn vim_next_position(&self, line: usize, col: usize) -> Option<(usize, usize)> {
        let line_len = self.lines[line].chars().count();
        if col < line_len {
            return Some((line, col + 1));
        }
        if line == self.lines.len() - 1 {
            return None;
        }
        Some((line + 1, 0))
    }

    // ------------------------------------------------------------------
    // Find motions (`f`/`F`/`t`/`T`, `;`, `,`)

    fn vim_perform_find(&mut self, op: Option<Operator>, spec: FindSpec) {
        let count = self.vim_pending_count();
        let (cl, cc) = (self.cursor_line, self.cursor_col);
        // Apply the find `count` times on the current line.
        let mut found = None;
        let mut pos = cc;
        for _ in 0..count.max(1) {
            let Some(i) = self.vim_find_char(spec, cl, pos) else {
                break;
            };
            found = Some(i);
            pos = i;
        }
        let Some(i) = found else {
            self.vim_after_action();
            return;
        };
        match op {
            None => {
                // Cursor positioning: `f`/`F` land on the char, `t`/`T`
                // adjacent to it.
                let col = match (spec.forward, spec.till) {
                    (true, true) => i.saturating_sub(1).max(self.line_start_col(cl)),
                    (false, true) => (i + 1).min(self.lines[cl].chars().count()),
                    _ => i,
                };
                self.set_cursor_col(col);
                self.vim_clamp_cursor();
            }
            Some(op) => {
                // Operator target (exclusive insertion point): inclusive
                // finds take the char after the match, till-finds the match
                // itself.
                let target_col = match (spec.forward, spec.till) {
                    (true, false) | (false, true) => i + 1,
                    (true, true) | (false, false) => i,
                };
                let target = (cl, target_col);
                if target == (cl, cc) {
                    self.vim_after_action();
                    return;
                }
                let (start, end) = if target > (cl, cc) {
                    ((cl, cc), target)
                } else {
                    (target, (cl, cc))
                };
                self.vim_operate_on_range(op, start, end);
            }
        }
        self.vim_after_action();
    }

    // ------------------------------------------------------------------
    // Simple edit commands

    /// `x`: delete the char under the cursor into the register. Returns
    /// whether a char was deleted.
    fn vim_x(&mut self) -> bool {
        let line_len = self.lines[self.cursor_line].chars().count();
        if self.cursor_col >= line_len {
            return false;
        }
        let start = (self.cursor_line, self.cursor_col);
        let end = (self.cursor_line, self.cursor_col + 1);
        self.push_undo_snapshot();
        self.history_index = -1;
        self.last_action = None;
        let text = self.vim_extract_range(start, end);
        self.vim_set_register(text, false);
        self.emit(EditorEvent::Changed(self.get_text()));
        self.refresh_autocomplete_after_edit(true);
        self.vim_clamp_cursor();
        true
    }

    /// `X`: delete the char before the cursor.
    fn vim_x_before(&mut self) {
        let start = self.line_start_col(self.cursor_line);
        if self.cursor_col > start {
            self.set_cursor_col(self.cursor_col - 1);
            self.vim_x();
        }
    }

    /// `r{char}`: replace the char under the cursor.
    fn vim_replace_char(&mut self, ch: char) {
        let line_len = self.lines[self.cursor_line].chars().count();
        if self.cursor_col >= line_len {
            return;
        }
        self.push_undo_snapshot();
        self.history_index = -1;
        self.last_action = None;
        let line = self.lines[self.cursor_line].clone();
        let head = char_prefix(&line, self.cursor_col);
        let tail = char_suffix(&line, self.cursor_col + 1);
        self.lines[self.cursor_line] = format!("{head}{ch}{tail}");
        self.emit(EditorEvent::Changed(self.get_text()));
        self.refresh_autocomplete_after_edit(true);
        self.vim_clamp_cursor();
    }

    /// Paste the register after (`true`) or before the cursor.
    fn vim_paste(&mut self, after: bool) {
        let count = self.vim_pending_count();
        let register = self.vim.as_ref().and_then(|vim| vim.register.clone());
        self.vim_after_action();
        let Some((lines, linewise)) = register else {
            return;
        };
        let text = std::iter::repeat_n(lines.join("\n"), count)
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.history_index = -1;
        self.last_action = None;
        if linewise {
            let paste_lines: Vec<String> = text.split('\n').map(str::to_string).collect();
            let at = if after {
                self.cursor_line + 1
            } else {
                self.cursor_line
            };
            for (offset, line) in paste_lines.iter().enumerate() {
                self.lines.insert(at + offset, line.clone());
            }
            self.cursor_line = at;
            self.set_cursor_col(
                self.vim_first_non_blank(at)
                    .unwrap_or_else(|| self.line_start_col(at)),
            );
            self.emit(EditorEvent::Changed(self.get_text()));
        } else {
            let line_len = self.lines[self.cursor_line].chars().count();
            if after && self.cursor_col < line_len {
                self.set_cursor_col(self.cursor_col + 1);
            }
            self.insert_text_at_cursor_internal(&text);
            // The cursor lands on the last pasted char.
            let new_len = self.lines[self.cursor_line].chars().count();
            self.set_cursor_col(self.cursor_col.min(new_len).saturating_sub(1));
        }
        self.refresh_autocomplete_after_edit(false);
        self.vim_clamp_cursor();
    }

    /// Submit from normal or visual mode (Enter stays a submit in every
    /// vim mode; the vim state resets to normal for the next prompt).
    fn vim_submit(&mut self) {
        if self.disable_submit {
            return;
        }
        self.vim_to_normal();
        self.submit_value();
    }

    /// Leave visual mode for normal mode, keeping the editor cursor.
    fn vim_to_normal(&mut self) {
        let Some(vim) = self.vim.as_mut() else {
            return;
        };
        vim.mode = VimMode::Normal;
        vim.reset_pending();
        vim.char_anchor = None;
        vim.vline_anchor = None;
        self.clear_selection();
        self.vim_clamp_cursor();
    }

    /// Adopt the editor cursor as the visual cursor (after an op moved it).
    fn vim_absorb_cursor(&mut self) {
        if let Some(vim) = self.vim.as_mut() {
            vim.visual_cursor = (self.cursor_line, self.cursor_col);
        }
    }

    // ------------------------------------------------------------------
    // Visual mode

    fn vim_visual_key(&mut self, input: &str) {
        match input {
            "escape" | "ctrl+[" => self.vim_to_normal(),
            "enter" => self.vim_submit(),
            "backspace" | "left" => {
                self.vim_visual_motion(VimMotion::Left, self.vim_pending_count());
            }
            "delete" => self.vim_visual_delete(),
            "right" | "space" => self.vim_visual_motion(VimMotion::Right, self.vim_pending_count()),
            "up" => self.vim_visual_motion(VimMotion::Up, self.vim_pending_count()),
            "down" => self.vim_visual_motion(VimMotion::Down, self.vim_pending_count()),
            "home" => self.vim_visual_motion(VimMotion::LineStart, self.vim_pending_count()),
            "end" => self.vim_visual_motion(VimMotion::LineEnd, self.vim_pending_count()),
            _ => {
                if self.kb_matches(input, "tui.input.submit") {
                    self.vim_submit();
                    return;
                }
                if self.kb_matches(input, "tui.input.newLine") {
                    self.vim_cancel_pending();
                    self.add_new_line();
                    return;
                }
                if let Some(printable) = decode_printable(input) {
                    if let Some(ch) = printable.chars().next() {
                        self.vim_visual_char(ch);
                    }
                }
            }
        }
    }

    fn vim_visual_char(&mut self, ch: char) {
        if ch.is_ascii_digit() && (ch != '0' || self.vim_pending_count_raw().is_some()) {
            let digit = usize::from(ch as u8 - b'0');
            if let Some(vim) = self.vim.as_mut() {
                vim.count = Some(vim.count.map_or(digit, |c| c * 10 + digit));
            }
            return;
        }
        // A pending `f`/`F`/`t`/`T` consumes the next char as the target.
        if let Some((_, forward, till)) = self.vim.as_mut().and_then(|vim| vim.find.take()) {
            let spec = FindSpec { ch, forward, till };
            if let Some(vim) = self.vim.as_mut() {
                vim.last_find = Some(spec);
            }
            self.vim_visual_find(spec);
            return;
        }
        // A pending text-object name consumes the object char.
        if let Some((_, around)) = self.vim.as_mut().and_then(|vim| vim.object.take()) {
            match VimObject::from_char(ch, around) {
                Some(object) => self.vim_apply_object(None, object),
                None => self.vim_cancel_pending(),
            }
            return;
        }
        // A pending `g` pairs with `g` (gg).
        if self.vim.as_ref().is_some_and(|vim| vim.g_pending) {
            if let Some(vim) = self.vim.as_mut() {
                vim.g_pending = false;
            }
            match ch {
                'g' => self.vim_visual_motion(VimMotion::DocStart, self.vim_pending_count()),
                _ => self.vim_cancel_pending(),
            }
            return;
        }
        match ch {
            'v' => match self.vim.as_ref().map(|vim| vim.mode) {
                Some(VimMode::VisualChar) => self.vim_to_normal(),
                Some(VimMode::VisualLine) => {
                    // `V` -> `v` switches to charwise keeping the selection start.
                    let start = self
                        .selection_range()
                        .map_or((self.cursor_line, self.cursor_col), |(start, _)| start);
                    if let Some(vim) = self.vim.as_mut() {
                        vim.mode = VimMode::VisualChar;
                        vim.vline_anchor = None;
                        vim.char_anchor = Some(start);
                        vim.visual_cursor = (self.cursor_line, self.cursor_col.saturating_sub(1));
                    }
                    self.vim_visual_sync();
                }
                _ => {}
            },
            'V' => match self.vim.as_ref().map(|vim| vim.mode) {
                Some(VimMode::VisualLine) => self.vim_to_normal(),
                Some(VimMode::VisualChar) => {
                    let start = self
                        .selection_range()
                        .map_or(self.cursor_line, |(start, _)| start.0);
                    if let Some(vim) = self.vim.as_mut() {
                        vim.mode = VimMode::VisualLine;
                        vim.char_anchor = None;
                        vim.vline_anchor = Some(start);
                    }
                    self.vim_visual_sync();
                }
                _ => {}
            },
            'd' | 'x' | 'X' | 'D' => self.vim_visual_delete(),
            'y' | 'Y' => self.vim_visual_yank(),
            'c' | 's' | 'S' | 'C' => self.vim_visual_change(),
            'p' | 'P' => self.vim_visual_paste(),
            'o' => self.vim_visual_swap_ends(),
            'i' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.object = Some((None, false));
                }
            }
            'a' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.object = Some((None, true));
                }
            }
            'u' | 'r' => {}
            'g' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.g_pending = true;
                }
            }
            'f' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.find = Some((None, true, false));
                }
            }
            'F' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.find = Some((None, false, false));
                }
            }
            't' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.find = Some((None, true, true));
                }
            }
            'T' => {
                if let Some(vim) = self.vim.as_mut() {
                    vim.find = Some((None, false, true));
                }
            }
            ';' | ',' => {
                if let Some(mut spec) = self.vim.as_ref().and_then(|vim| vim.last_find) {
                    if ch == ',' {
                        spec.forward = !spec.forward;
                        if let Some(vim) = self.vim.as_mut() {
                            vim.last_find = Some(spec);
                        }
                    }
                    self.vim_visual_find(spec);
                }
            }
            'h' => self.vim_visual_motion(VimMotion::Left, 1),
            'l' => self.vim_visual_motion(VimMotion::Right, 1),
            'j' => self.vim_visual_motion(VimMotion::Down, 1),
            'k' => self.vim_visual_motion(VimMotion::Up, 1),
            'w' => self.vim_visual_motion(VimMotion::WordForward { big: false }, 1),
            'W' => self.vim_visual_motion(VimMotion::WordForward { big: true }, 1),
            'b' => self.vim_visual_motion(VimMotion::WordBack { big: false }, 1),
            'B' => self.vim_visual_motion(VimMotion::WordBack { big: true }, 1),
            'e' => self.vim_visual_motion(VimMotion::WordEnd { big: false }, 1),
            'E' => self.vim_visual_motion(VimMotion::WordEnd { big: true }, 1),
            '0' => self.vim_visual_motion(VimMotion::LineStart, 1),
            '^' => self.vim_visual_motion(VimMotion::FirstNonBlank, 1),
            '$' => self.vim_visual_motion(VimMotion::LineEnd, 1),
            '%' => self.vim_visual_motion(VimMotion::Percent, 1),
            'G' => self.vim_visual_motion(VimMotion::DocEnd, 1),
            _ => self.vim_cancel_pending(),
        }
    }

    fn vim_enter_visual(&mut self, mode: VimMode) {
        let Some(vim) = self.vim.as_mut() else {
            return;
        };
        vim.reset_pending();
        vim.mode = mode;
        let cursor = (self.cursor_line, self.cursor_col);
        vim.visual_cursor = cursor;
        match mode {
            VimMode::VisualChar => {
                vim.char_anchor = Some(cursor);
                vim.vline_anchor = None;
                self.selection_anchor = Some(cursor);
            }
            VimMode::VisualLine => {
                vim.vline_anchor = Some(cursor.0);
                vim.char_anchor = None;
                self.selection_anchor = Some((cursor.0, self.line_start_col(cursor.0)));
                self.set_cursor_col(self.lines[cursor.0].chars().count());
            }
            _ => {}
        }
    }

    /// Apply a find spec to the visual cursor.
    fn vim_visual_find(&mut self, spec: FindSpec) {
        let count = self.vim_pending_count();
        let Some((vl, vc)) = self.vim.as_ref().map(|vim| vim.visual_cursor) else {
            return;
        };
        let mut found = None;
        let mut pos = vc;
        for _ in 0..count.max(1) {
            let Some(i) = self.vim_find_char(spec, vl, pos) else {
                break;
            };
            found = Some(i);
            pos = i;
        }
        let Some(i) = found else {
            self.vim_after_action();
            return;
        };
        let col = match (spec.forward, spec.till) {
            (true, true) => i.saturating_sub(1),
            (false, true) => i + 1,
            _ => i,
        };
        if let Some(vim) = self.vim.as_mut() {
            vim.visual_cursor = (vl, col);
        }
        self.vim_visual_sync();
        self.vim_after_action();
    }

    /// Move the visual cursor with a motion and re-sync the selection.
    fn vim_visual_motion(&mut self, motion: VimMotion, count: usize) {
        let Some(cursor) = self.vim.as_ref().map(|vim| vim.visual_cursor) else {
            return;
        };
        match motion {
            VimMotion::Down | VimMotion::Up => {
                // Move the real editor cursor from the visual cursor so the
                // visual-line map drives the sticky column.
                self.cursor_line = cursor.0;
                self.set_cursor_col(cursor.1);
                let delta = if motion == VimMotion::Down {
                    count as isize
                } else {
                    -(count as isize)
                };
                self.move_cursor(delta, 0);
                self.vim_absorb_cursor();
            }
            VimMotion::DocStart => {
                let line = (count.max(1) - 1).min(self.lines.len() - 1);
                let col = self
                    .vim_first_non_blank(line)
                    .unwrap_or_else(|| self.line_start_col(line));
                if let Some(vim) = self.vim.as_mut() {
                    vim.visual_cursor = (line, col);
                }
            }
            VimMotion::DocEnd => {
                let line = self.lines.len() - 1;
                let col = self
                    .vim_first_non_blank(line)
                    .unwrap_or_else(|| self.line_start_col(line));
                if let Some(vim) = self.vim.as_mut() {
                    vim.visual_cursor = (line, col);
                }
            }
            VimMotion::Percent => {
                if let Some((tl, tc)) = self.vim_percent_target(cursor.0, cursor.1) {
                    let col = if tc > cursor.1 { tc - 1 } else { tc };
                    if let Some(vim) = self.vim.as_mut() {
                        vim.visual_cursor = (tl, col);
                    }
                }
            }
            _ => {
                if let Some((tl, tc)) =
                    self.vim_char_motion_target(motion, cursor.0, cursor.1, count)
                {
                    let col = match motion {
                        VimMotion::WordEnd { .. } | VimMotion::LineEnd => tc.saturating_sub(1),
                        _ => tc,
                    };
                    if let Some(vim) = self.vim.as_mut() {
                        vim.visual_cursor = (tl, col);
                    }
                }
            }
        }
        self.vim_visual_sync();
        self.vim_after_action();
    }

    /// Mirror the visual state onto the editor cursor and selection anchor.
    fn vim_visual_sync(&mut self) {
        let Some(vim) = self.vim.as_ref() else {
            return;
        };
        let (mode, anchor, cursor) = (vim.mode, vim.char_anchor, vim.visual_cursor);
        let vline_anchor = vim.vline_anchor;
        match mode {
            VimMode::VisualChar => {
                let Some(anchor) = anchor else {
                    return;
                };
                if anchor == cursor {
                    self.selection_anchor = None;
                    self.cursor_line = cursor.0;
                    self.set_cursor_col(cursor.1);
                    return;
                }
                let (start, end) = if anchor < cursor {
                    (anchor, cursor)
                } else {
                    (cursor, anchor)
                };
                // Vim's charwise selection includes the char under the
                // cursor; the editor's half-open selection gains it by
                // parking the cursor one insertion point past the vim
                // cursor.
                let end_len = self.lines[end.0].chars().count();
                let end_col = if end.1 < end_len { end.1 + 1 } else { end.1 };
                self.selection_anchor = Some(start);
                self.cursor_line = end.0;
                self.set_cursor_col(end_col);
            }
            VimMode::VisualLine => {
                let Some(anchor_line) = vline_anchor else {
                    return;
                };
                self.selection_anchor = Some((anchor_line, self.line_start_col(anchor_line)));
                self.cursor_line = cursor.0;
                self.set_cursor_col(self.lines[cursor.0].chars().count());
            }
            _ => {}
        }
    }

    fn vim_visual_delete(&mut self) {
        let mode = self.vim_mode();
        match mode {
            VimMode::VisualChar => {
                let Some(text) = self.selection_text() else {
                    return;
                };
                self.delete_selection().ok();
                self.vim_set_register(text.split('\n').map(str::to_string).collect(), false);
            }
            VimMode::VisualLine => {
                let (start, end) = self.vim_visual_lines();
                self.vim_delete_lines(start, end);
            }
            _ => return,
        }
        self.vim_to_normal();
    }

    fn vim_visual_yank(&mut self) {
        let mode = self.vim_mode();
        match mode {
            VimMode::VisualChar => {
                let Some(text) = self.selection_text() else {
                    return;
                };
                self.vim_set_register(text.split('\n').map(str::to_string).collect(), false);
                let start = self
                    .selection_range()
                    .map_or((self.cursor_line, self.cursor_col), |(start, _)| start);
                self.cursor_line = start.0;
                self.set_cursor_col(start.1);
            }
            VimMode::VisualLine => {
                let (start, end) = self.vim_visual_lines();
                let lines = self.lines[start..=end].to_vec();
                self.vim_set_register(lines, true);
                self.cursor_line = start;
                self.set_cursor_col(
                    self.vim_first_non_blank(start)
                        .unwrap_or_else(|| self.line_start_col(start)),
                );
            }
            _ => return,
        }
        self.vim_to_normal();
    }

    fn vim_visual_change(&mut self) {
        let mode = self.vim_mode();
        match mode {
            VimMode::VisualChar => {
                if self.selection_text().is_none() {
                    return;
                }
                self.delete_selection().ok();
            }
            VimMode::VisualLine => {
                let (start, end) = self.vim_visual_lines();
                self.push_undo_snapshot();
                self.history_index = -1;
                self.last_action = None;
                // The hidden bang prefix on line 0 survives a change.
                let prefix = if start == 0 {
                    char_prefix(&self.lines[0], self.line_start_col(0))
                } else {
                    String::new()
                };
                let prefix_len = prefix.chars().count();
                self.lines.splice(start..=end, std::iter::once(prefix));
                self.cursor_line = start;
                self.set_cursor_col(prefix_len);
                self.emit(EditorEvent::Changed(self.get_text()));
                self.refresh_autocomplete_after_edit(true);
            }
            _ => return,
        }
        self.vim_to_normal();
        self.vim_enter_insert();
    }

    fn vim_visual_paste(&mut self) {
        let Some((lines, linewise)) = self
            .vim
            .as_ref()
            .and_then(|vim| vim.register.clone())
            .filter(|(lines, _)| !lines.is_empty())
        else {
            return;
        };
        match self.vim_mode() {
            VimMode::VisualChar => {
                if self.selection_text().is_none() {
                    return;
                }
                self.delete_selection().ok();
                if linewise {
                    // A linewise register pasted over a charwise selection
                    // splits the line at the paste point.
                    let at = self.cursor_line;
                    let (before, after) = split_at_char(&self.lines[at], self.cursor_col);
                    let mut new_lines: Vec<String> = Vec::new();
                    new_lines.push(before);
                    new_lines.extend(lines);
                    new_lines.push(after);
                    self.lines.splice(at..=at, new_lines);
                    self.cursor_line = at + 1;
                    self.set_cursor_col(
                        self.vim_first_non_blank(self.cursor_line)
                            .unwrap_or_else(|| self.line_start_col(self.cursor_line)),
                    );
                    self.emit(EditorEvent::Changed(self.get_text()));
                } else {
                    self.insert_text_at_cursor_internal(&lines.join("\n"));
                    let new_len = self.lines[self.cursor_line].chars().count();
                    self.set_cursor_col(self.cursor_col.min(new_len).saturating_sub(1));
                }
            }
            VimMode::VisualLine => {
                let (start, end) = self.vim_visual_lines();
                self.push_undo_snapshot();
                self.history_index = -1;
                self.last_action = None;
                self.lines.drain(start..=end);
                if self.lines.is_empty() {
                    self.lines.push(String::new());
                }
                let at = start.min(self.lines.len() - 1);
                for (offset, line) in lines.iter().enumerate() {
                    self.lines.insert(at + offset, line.clone());
                }
                self.cursor_line = at;
                self.set_cursor_col(
                    self.vim_first_non_blank(at)
                        .unwrap_or_else(|| self.line_start_col(at)),
                );
                self.emit(EditorEvent::Changed(self.get_text()));
                self.refresh_autocomplete_after_edit(true);
            }
            _ => return,
        }
        self.vim_to_normal();
    }

    /// Swap the visual selection ends (`o`).
    fn vim_visual_swap_ends(&mut self) {
        let Some(vim) = self.vim.as_ref() else {
            return;
        };
        let (mode, char_anchor, vline_anchor, cursor) = (
            vim.mode,
            vim.char_anchor,
            vim.vline_anchor,
            vim.visual_cursor,
        );
        match mode {
            VimMode::VisualChar => {
                let Some(anchor) = char_anchor else {
                    return;
                };
                let Some(vim) = self.vim.as_mut() else {
                    return;
                };
                vim.char_anchor = Some(cursor);
                vim.visual_cursor = anchor;
            }
            VimMode::VisualLine => {
                let Some(anchor_line) = vline_anchor else {
                    return;
                };
                let Some(vim) = self.vim.as_mut() else {
                    return;
                };
                vim.vline_anchor = Some(cursor.0);
                vim.visual_cursor = (anchor_line, cursor.1);
            }
            _ => return,
        }
        self.vim_visual_sync();
    }

    // ------------------------------------------------------------------
    // Shared helpers

    fn vim_mode(&self) -> VimMode {
        self.vim.as_ref().map_or(VimMode::Normal, |vim| vim.mode)
    }

    /// The ordered line span of a linewise visual selection.
    fn vim_visual_lines(&self) -> (usize, usize) {
        self.vim.as_ref().map_or((0, 0), |vim| {
            let anchor = vim.vline_anchor.unwrap_or(0);
            (
                anchor.min(vim.visual_cursor.0),
                anchor.max(vim.visual_cursor.0),
            )
        })
    }

    /// Clamp the editor cursor to normal-mode semantics: ON a character,
    /// never inside the hidden bang prefix, never mid-marker.
    fn vim_clamp_cursor(&mut self) {
        if self.vim_mode() != VimMode::Normal {
            return;
        }
        let line = self.cursor_line;
        let line_len = self.lines[line].chars().count();
        let start = self.line_start_col(line);
        let max = if line_len > start {
            line_len - 1
        } else {
            start
        };
        if self.cursor_col > max {
            self.set_cursor_col(max);
        }
        if self.cursor_col < start {
            self.set_cursor_col(start);
        }
        // Snap out of atomic paste markers: the cursor never lands
        // mid-marker.
        for seg in self.segment(&self.lines[line]) {
            let seg_len = seg.segment.chars().count();
            if seg_len <= 1 {
                continue;
            }
            if self.cursor_col > seg.index && self.cursor_col < seg.index + seg_len {
                self.set_cursor_col(seg.index);
                break;
            }
        }
    }

    /// Whether the char at `(line, col)` belongs to an atomic paste marker.
    fn is_atomic_at(&self, line: usize, col: usize) -> bool {
        let text = char_suffix(&self.lines[line], col);
        self.segment(&text)
            .first()
            .is_some_and(|seg| is_atomic_marker(&seg.segment))
    }
}

impl VimObject {
    fn from_char(ch: char, around: bool) -> Option<Self> {
        Some(match ch {
            'w' => VimObject::Word { around, big: false },
            'W' => VimObject::Word { around, big: true },
            '(' | ')' | 'b' => VimObject::Pair {
                open: '(',
                close: ')',
                around,
            },
            '[' | ']' => VimObject::Pair {
                open: '[',
                close: ']',
                around,
            },
            '{' | '}' | 'B' => VimObject::Pair {
                open: '{',
                close: '}',
                around,
            },
            '<' | '>' => VimObject::Pair {
                open: '<',
                close: '>',
                around,
            },
            '"' | '\'' | '`' => VimObject::Quote { q: ch, around },
            _ => return None,
        })
    }
}
