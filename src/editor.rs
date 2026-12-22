//! Commit message editor: a text area with basic Vim bindings.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Modifier, Style},
    widgets::Block,
};
use tui_textarea::{CursorMove, TextArea};

/// What saving the commit editor should do.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorIntent {
    Commit,
    Amend,
    /// Rewrite this commit's message and replay the commits after it.
    Reword { hash: String },
}

/// What a keypress asks of whoever opened the editor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditorOutcome {
    Continue,
    Save,
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditorMode {
    Normal,
    Insert,
    /// Vim charwise visual mode (`v`): motions extend a selection.
    Visual,
    /// Vim linewise visual mode (`V`): selects whole lines from the anchor row.
    VisualLine,
}

pub struct EditorState {
    pub textarea: TextArea<'static>,
    pub mode: EditorMode,
    pub title: String,
    pub comments: Vec<String>,
    pub pending_colon: bool,
    pub pending_ctrl_c: bool,
    pub pending_d: bool,
    pub pending_y: bool,
    pub pending_g: bool,
    /// Row where linewise visual mode (`V`) started.
    pub visual_line_anchor: usize,
    /// Whether the yank buffer holds whole lines (`dd`, `V y`), so `p`/`P`
    /// paste below/above the current line instead of at the cursor.
    pub yank_linewise: bool,
    pub intent: EditorIntent,
}

impl EditorState {
    pub fn new(title: String, initial_message: String, comments: Vec<String>, intent: EditorIntent) -> Self {
        let lines: Vec<String> = if initial_message.is_empty() {
            vec![String::new()]
        } else {
            initial_message.lines().map(String::from).collect()
        };
        let mut textarea = TextArea::new(lines);
        // Remove default block borders and cursor-line underline
        textarea.set_block(Block::default());
        textarea.set_cursor_line_style(Style::default());
        // We drive the real terminal cursor ourselves (see ui/editor.rs) so its
        // shape can switch between a block (Normal) and a bar (Insert), like
        // (neo)vim. Disable tui-textarea's own fake highlighted-cell cursor so
        // the two don't overlap.
        textarea.set_cursor_style(Style::default());
        textarea.set_selection_style(
            Style::default().add_modifier(Modifier::REVERSED),
        );
        // Position cursor at end of first line (matching original behavior)
        textarea.move_cursor(CursorMove::End);
        Self {
            textarea,
            mode: EditorMode::Insert,
            title,
            comments,
            pending_colon: false,
            pending_ctrl_c: false,
            pending_d: false,
            pending_y: false,
            pending_g: false,
            visual_line_anchor: 0,
            yank_linewise: false,
            intent,
        }
    }

    /// Returns the commit message (lines joined, trimmed).
    pub fn message(&self) -> String {
        self.textarea.lines().join("\n").trim().to_string()
    }

    /// Apply a keypress.
    pub fn handle_key(&mut self, key: KeyEvent) -> EditorOutcome {
        // Ctrl-C Ctrl-C (Emacs-style): first press arms, second press saves.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.pending_ctrl_c = !self.pending_ctrl_c;
            return if self.pending_ctrl_c { EditorOutcome::Continue } else { EditorOutcome::Save };
        }
        self.pending_ctrl_c = false;

        let mut outcome = EditorOutcome::Continue;
        let textarea = &mut self.textarea;
        match self.mode {
            EditorMode::Insert => {
                if key.code == KeyCode::Esc {
                    self.mode = EditorMode::Normal;
                } else {
                    textarea.input(key);
                }
            }
            EditorMode::Normal if self.pending_colon => {
                match key.code {
                    KeyCode::Char('w') => return EditorOutcome::Continue, // wait for 'q'
                    KeyCode::Char('q') => outcome = EditorOutcome::Save,
                    _ => {}
                }
                self.pending_colon = false;
            }
            EditorMode::Normal if self.pending_d => {
                self.pending_d = false;
                match key.code {
                    KeyCode::Char('d') => {
                        // dd: delete entire line
                        let (row, _) = textarea.cursor();
                        delete_lines(textarea, row, row);
                        self.yank_linewise = true;
                    }
                    KeyCode::Char('w') => { // dw
                        textarea.delete_next_word();
                        self.yank_linewise = false;
                    }
                    KeyCode::Char('$') => { // d$
                        textarea.delete_line_by_end();
                        self.yank_linewise = false;
                    }
                    _ => {} // any other key cancels
                }
            }
            EditorMode::Normal if self.pending_y => {
                self.pending_y = false;
                if key.code == KeyCode::Char('y') {
                    // yy: yank the current line
                    let (row, col) = textarea.cursor();
                    let text = textarea.lines()[row].clone() + "\n";
                    textarea.set_yank_text(text);
                    textarea.move_cursor(CursorMove::Jump(row as u16, col as u16));
                    self.yank_linewise = true;
                }
            }
            EditorMode::Normal | EditorMode::Visual | EditorMode::VisualLine if self.pending_g => {
                self.pending_g = false;
                if key.code == KeyCode::Char('g') {
                    textarea.move_cursor(CursorMove::Top);
                }
            }
            EditorMode::Visual => match key.code {
                KeyCode::Esc | KeyCode::Char('v') => {
                    textarea.cancel_selection();
                    self.mode = EditorMode::Normal;
                }
                KeyCode::Char('g') => self.pending_g = true,
                KeyCode::Char('y') => {
                    let start = select_inclusive(textarea);
                    textarea.copy();
                    self.yank_linewise = false;
                    if let Some((row, col)) = start {
                        textarea.move_cursor(CursorMove::Jump(row as u16, col as u16));
                    }
                    self.mode = EditorMode::Normal;
                }
                KeyCode::Char('d' | 'x') => {
                    select_inclusive(textarea);
                    textarea.cut();
                    self.yank_linewise = false;
                    self.mode = EditorMode::Normal;
                }
                KeyCode::Char('c') => {
                    select_inclusive(textarea);
                    textarea.cut();
                    self.yank_linewise = false;
                    self.mode = EditorMode::Insert;
                }
                _ => editor_motion(textarea, key.code),
            },
            EditorMode::VisualLine => {
                let (row, _) = textarea.cursor();
                let first = self.visual_line_anchor.min(row);
                let last = self.visual_line_anchor.max(row);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('V') => self.mode = EditorMode::Normal,
                    KeyCode::Char('g') => self.pending_g = true,
                    KeyCode::Char('y') => {
                        let text = textarea.lines()[first..=last].join("\n") + "\n";
                        textarea.set_yank_text(text);
                        textarea.move_cursor(CursorMove::Jump(first as u16, 0));
                        self.yank_linewise = true;
                        self.mode = EditorMode::Normal;
                    }
                    KeyCode::Char('d' | 'x') => {
                        delete_lines(textarea, first, last);
                        self.yank_linewise = true;
                        self.mode = EditorMode::Normal;
                    }
                    KeyCode::Char('c') => {
                        // Replace the lines with a single empty line and start typing.
                        let text = textarea.lines()[first..=last].join("\n") + "\n";
                        let end_col = textarea.lines()[last].chars().count();
                        select_range(textarea, (first, 0), (last, end_col));
                        textarea.cut();
                        textarea.set_yank_text(text);
                        self.yank_linewise = true;
                        self.mode = EditorMode::Insert;
                    }
                    code => editor_motion(textarea, code),
                }
            }
            EditorMode::Normal => match key.code {
                // Mode transitions
                KeyCode::Char('i') => self.mode = EditorMode::Insert,
                KeyCode::Char('v') => {
                    textarea.start_selection();
                    self.mode = EditorMode::Visual;
                }
                KeyCode::Char('V') => {
                    self.visual_line_anchor = textarea.cursor().0;
                    self.mode = EditorMode::VisualLine;
                }
                KeyCode::Char('a') => {
                    self.mode = EditorMode::Insert;
                    textarea.move_cursor(CursorMove::Forward);
                }
                KeyCode::Char('A') => {
                    self.mode = EditorMode::Insert;
                    textarea.move_cursor(CursorMove::End);
                }
                KeyCode::Char('o') => {
                    textarea.move_cursor(CursorMove::End);
                    textarea.insert_newline();
                    self.mode = EditorMode::Insert;
                }
                KeyCode::Char('O') => {
                    textarea.move_cursor(CursorMove::Head);
                    textarea.insert_newline();
                    textarea.move_cursor(CursorMove::Up);
                    self.mode = EditorMode::Insert;
                }
                KeyCode::Char('g') => self.pending_g = true,
                // Editing
                KeyCode::Char('x') => { textarea.delete_next_char(); }
                KeyCode::Char('d') => self.pending_d = true,
                KeyCode::Char('y') => self.pending_y = true,
                KeyCode::Char('u') => { textarea.undo(); }
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => { textarea.redo(); }
                // Save / abort
                KeyCode::Enter => outcome = EditorOutcome::Save,
                KeyCode::Char('q') => outcome = EditorOutcome::Abort,
                KeyCode::Char(':') => self.pending_colon = true,
                // Paste the yank buffer after (p) or at (P) the cursor
                KeyCode::Char('p') if self.yank_linewise => paste_lines(textarea, true),
                KeyCode::Char('P') if self.yank_linewise => paste_lines(textarea, false),
                KeyCode::Char('p') => {
                    if !cursor_at_line_end(textarea) {
                        textarea.move_cursor(CursorMove::Forward);
                    }
                    textarea.paste();
                }
                KeyCode::Char('P') => { textarea.paste(); }
                code => editor_motion(textarea, code),
            },
        }

        self.refresh_line_highlight();

        outcome
    }

    /// Highlight the rows covered by linewise visual mode (tui-textarea's own
    /// selection is charwise and tied to the cursor, so it can't express this).
    fn refresh_line_highlight(&mut self) {
        self.textarea.clear_custom_highlight();
        if self.mode != EditorMode::VisualLine {
            return;
        }
        let (row, _) = self.textarea.cursor();
        let first = self.visual_line_anchor.min(row);
        let last = self.visual_line_anchor.max(row);
        let end = self.textarea.lines()[last].len();
        self.textarea.custom_highlight(
            ((first, 0), (last, end)),
            Style::default().add_modifier(Modifier::REVERSED),
            1,
        );
    }
}

/// Cursor motions shared by the editor's Normal and Visual modes.
fn editor_motion(textarea: &mut TextArea<'static>, code: KeyCode) {
    let motion = match code {
        KeyCode::Char('h') | KeyCode::Left => CursorMove::Back,
        KeyCode::Char('l') | KeyCode::Right => CursorMove::Forward,
        KeyCode::Char('j') | KeyCode::Down => CursorMove::Down,
        KeyCode::Char('k') | KeyCode::Up => CursorMove::Up,
        KeyCode::Char('w') => CursorMove::WordForward,
        KeyCode::Char('b') => CursorMove::WordBack,
        KeyCode::Char('e') => CursorMove::WordEnd,
        KeyCode::Char('0') => CursorMove::Head,
        KeyCode::Char('$') => CursorMove::End,
        KeyCode::Char('G') => CursorMove::Bottom,
        _ => return,
    };
    textarea.move_cursor(motion);
}

fn cursor_at_line_end(textarea: &TextArea<'static>) -> bool {
    let (row, col) = textarea.cursor();
    textarea.lines().get(row).is_none_or(|line| col >= line.chars().count())
}

/// tui-textarea selections exclude the cell at their end; Vim's visual mode
/// includes both the anchor and the cursor cell. Re-anchor the selection so it
/// covers the same span inclusively. Returns the selection start.
fn select_inclusive(textarea: &mut TextArea<'static>) -> Option<(usize, usize)> {
    let (start, end) = textarea.selection_range()?;
    textarea.cancel_selection();
    textarea.move_cursor(CursorMove::Jump(start.0 as u16, start.1 as u16));
    textarea.start_selection();
    textarea.move_cursor(CursorMove::Jump(end.0 as u16, end.1 as u16));
    if !cursor_at_line_end(textarea) {
        textarea.move_cursor(CursorMove::Forward);
    }
    Some(start)
}

/// Select the text between two (row, char column) positions.
fn select_range(textarea: &mut TextArea<'static>, start: (usize, usize), end: (usize, usize)) {
    textarea.cancel_selection();
    textarea.move_cursor(CursorMove::Jump(start.0 as u16, start.1 as u16));
    textarea.start_selection();
    textarea.move_cursor(CursorMove::Jump(end.0 as u16, end.1 as u16));
}

/// Delete rows `first..=last` (with their line breaks) into the yank buffer as
/// linewise text, leaving the cursor at the start of the line that took their place.
fn delete_lines(textarea: &mut TextArea<'static>, first: usize, last: usize) {
    let lines = textarea.lines();
    let text = lines[first..=last].join("\n") + "\n";
    let width = |row: usize| lines[row].chars().count();
    let (start, end) = if last + 1 < lines.len() {
        ((first, 0), (last + 1, 0))
    } else if first > 0 {
        // Last line of the buffer: take the preceding line break instead.
        ((first - 1, width(first - 1)), (last, width(last)))
    } else {
        ((0, 0), (last, width(last)))
    };
    select_range(textarea, start, end);
    textarea.cut();
    textarea.set_yank_text(text);
    textarea.move_cursor(CursorMove::Jump(first as u16, 0));
}

/// Paste linewise yank text as whole lines below (`p`) or above (`P`) the cursor line.
fn paste_lines(textarea: &mut TextArea<'static>, below: bool) {
    let text = textarea.yank_text();
    let body = text.strip_suffix('\n').unwrap_or(&text);
    let (row, _) = textarea.cursor();
    if below {
        textarea.move_cursor(CursorMove::End);
        textarea.insert_newline();
        textarea.insert_str(body);
        textarea.move_cursor(CursorMove::Jump((row + 1) as u16, 0));
    } else {
        textarea.move_cursor(CursorMove::Head);
        textarea.insert_str(body);
        textarea.insert_newline();
        textarea.move_cursor(CursorMove::Jump(row as u16, 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> EditorState {
        EditorState::new(String::new(), text.to_string(), Vec::new(), EditorIntent::Commit)
    }

    /// Type `keys`, where `\x1b` is Esc and `\n` Enter. Returns the last outcome.
    fn press(editor: &mut EditorState, keys: &str) -> EditorOutcome {
        let mut outcome = EditorOutcome::Continue;
        for c in keys.chars() {
            let code = match c {
                '\x1b' => KeyCode::Esc,
                '\n' => KeyCode::Enter,
                c => KeyCode::Char(c),
            };
            outcome = editor.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        outcome
    }

    /// The text after pressing `keys` in Normal mode at the start of `text`.
    fn edited(text: &str, keys: &str) -> String {
        let mut editor = editor(text);
        press(&mut editor, "\x1bgg0");
        press(&mut editor, keys);
        editor.textarea.lines().join("\n")
    }

    #[test]
    fn normal_mode_edits() {
        assert_eq!(edited("one\ntwo\nthree", "dd"), "two\nthree");
        assert_eq!(edited("one\ntwo", "ddp"), "two\none");
        assert_eq!(edited("one\ntwo", "Gdd"), "one");
        assert_eq!(edited("one\ntwo", "yyP"), "one\none\ntwo");
        assert_eq!(edited("one two", "wd$"), "one ");
        assert_eq!(edited("one", "x"), "ne");
        assert_eq!(edited("one", "xu"), "one");
        assert_eq!(edited("one", "onew\x1b"), "one\nnew");
        assert_eq!(edited("one", "Onew\x1b"), "new\none");
    }

    #[test]
    fn visual_mode_edits() {
        assert_eq!(edited("abcd", "lvld"), "ad");
        assert_eq!(edited("abcd", "vlcX\x1b"), "Xcd");
        assert_eq!(edited("abcd", "vly$p"), "abcdab");
        assert_eq!(edited("1\n2\n3", "Vjd"), "3");
        assert_eq!(edited("1\n2\n3", "VjyGp"), "1\n2\n3\n1\n2");
        assert_eq!(edited("1\n2\n3", "VjcX\x1b"), "X\n3");
    }

    #[test]
    fn save_and_abort_keys() {
        assert_eq!(press(&mut editor("m"), "\x1b:wq"), EditorOutcome::Save);
        assert_eq!(press(&mut editor("m"), "\x1b\n"), EditorOutcome::Save);
        assert_eq!(press(&mut editor("m"), "\x1bq"), EditorOutcome::Abort);
        assert_eq!(press(&mut editor("m"), "q\n"), EditorOutcome::Continue, "typed in Insert mode");

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let mut e = editor("m");
        assert_eq!(e.handle_key(ctrl_c), EditorOutcome::Continue);
        assert_eq!(e.handle_key(ctrl_c), EditorOutcome::Save);
    }
}
