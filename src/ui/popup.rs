use ratatui::{
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};
use crate::keybindings::{chord_commands, COMMANDS};
use crate::app::{PaletteState, Scroll, BranchNameInputState, BranchNameMode, BranchPickerMode, BranchPickerState, CommitPickerState, CommitPreview, FixupMode, StashListState};

/// Bordered block with a centered title.
fn popup_block<'a>(title: impl Into<Line<'a>>, color: Color) -> Block<'a> {
    Block::default()
        .title(title)
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_style(Style::new().fg(color))
}

fn hint(text: &str) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), Style::new().fg(Color::DarkGray)))
}

/// Clear a centered area of `percent_x` × `percent_y` and draw `lines` in it.
fn render_popup(f: &mut Frame, area: Rect, (percent_x, percent_y): (u16, u16), block: Block, lines: Vec<Line>) {
    draw_popup(f, centered_rect(percent_x, percent_y, area), block, lines);
}

fn draw_popup(f: &mut Frame, popup_area: Rect, block: Block, lines: Vec<Line>) {
    f.render_widget(Clear, popup_area);
    f.render_widget(Paragraph::new(lines).block(block), popup_area);
}

/// The submenu shown after the first key of a chord, listing its commands.
pub fn render_chord_menu(f: &mut Frame, area: Rect, prefix: char) {
    let (title, color) = match prefix {
        'c' => (" Commit ", Color::Green),
        'r' => (" Rebase ", Color::Red),
        'p' => (" Push ", Color::Cyan),
        'z' => (" Stash ", Color::Magenta),
        'b' => (" Branch ", Color::LightGreen),
        _ => return,
    };
    let key_style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
    let mut lines = vec![Line::from("")];
    lines.extend(chord_commands(prefix).map(|(key, command)| {
        Line::from(vec![Span::styled(format!("  {key}  "), key_style), Span::raw(command.name)])
    }));
    lines.push(Line::from(""));
    lines.push(hint("  Esc / any other key: cancel"));

    // As tall as its content, plus the borders.
    let height = lines.len() as u16 + 2;
    let popup_area = centered_rect(50, 100, area).centered_vertically(Constraint::Length(height));
    draw_popup(f, popup_area, popup_block(title, color), lines);
}

/// Rows for a scrolling list popup of `size`: the window of `items` around
/// `cursor`, then the hint. `row` renders one item, given whether it's selected.
fn list_lines<T>(
    area: Rect,
    size: (u16, u16),
    items: &[T],
    cursor: usize,
    hint_text: &str,
    row: impl Fn(&T, bool) -> Line<'static>,
) -> Vec<Line<'static>> {
    // Leave room for the borders, the blank first line and the hint.
    let height = centered_rect(size.0, size.1, area).height.saturating_sub(4) as usize;
    let start = (cursor + 1).saturating_sub(height);

    let mut lines = vec![Line::from("")];
    lines.extend(
        items
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
            .map(|(i, item)| row(item, i == cursor)),
    );
    lines.push(Line::from(""));
    lines.push(hint(hint_text));
    lines
}

/// A single-line text prompt.
fn render_prompt(f: &mut Frame, area: Rect, title: &str, prompt: String, hint_text: &str) {
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(prompt, Style::new().fg(Color::White))),
        Line::from(""),
        hint(hint_text),
    ];
    render_popup(f, area, (50, 20), popup_block(title.to_string(), Color::LightGreen), lines);
}

fn selection_prefix(selected: bool) -> &'static str {
    if selected { "> " } else { "  " }
}

pub fn render_help(f: &mut Frame, area: Rect, scroll: &Scroll) {
    let section = |s: &'static str| Line::from(Span::styled(
        s, Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    let key = |k: &'static str, desc: &'static str| Line::from(vec![
        Span::styled(k, Style::new().fg(Color::Cyan)),
        Span::raw(desc),
    ]);

    let help_lines = vec![
        section("  Navigation"),
        key("  j / ↓       ", "Move down"),
        key("  k / ↑       ", "Move up"),
        key("  Tab         ", "Expand / collapse diff"),
        key("  Enter       ", "Preview commit"),
        Line::from(""),
        section("  Staging"),
        key("  s           ", "Stage file or hunk at point"),
        key("  u           ", "Unstage file or hunk at point"),
        key("  x           ", "Discard changes at point"),
        key("  S           ", "Stage all changes"),
        key("  U           ", "Unstage all changes"),
        Line::from(""),
        section("  Commits"),
        key("  c           ", "Open commit menu"),
        key("  c c         ", "Commit staged changes"),
        key("  c a         ", "Amend last commit"),
        key("  c F         ", "Instant fixup into a commit"),
        key("  c S         ", "Instant squash into a commit"),
        key("  r w         ", "Reword a commit's message"),
        key("  r k         ", "Remove a commit"),
        Line::from(""),
        section("  Stash"),
        key("  z           ", "Open stash menu"),
        key("  z z         ", "Stash changes"),
        key("  z p         ", "Pop latest stash"),
        key("  z a         ", "Apply latest stash"),
        key("  z d         ", "Drop latest stash"),
        key("  z l         ", "List stashes"),
        Line::from(""),
        section("  Remotes"),
        key("  p           ", "Open push menu"),
        key("  p p         ", "Push to upstream"),
        key("  p f         ", "Force-push (--force-with-lease)"),
        key("  F           ", "Pull from upstream"),
        Line::from(""),
        section("  Branches"),
        key("  b           ", "Open branch menu"),
        key("  b b         ", "Checkout branch"),
        key("  b c         ", "Create & checkout new branch"),
        key("  b d         ", "Delete branch"),
        key("  b r         ", "Rename current branch"),
        Line::from(""),
        section("  Views & misc"),
        key("  l           ", "Switch to log view"),
        key("  /           ", "Filter log by hash/author/message (in log view)"),
        key("  Esc         ", "Clear log filter"),
        key("  g           ", "Refresh"),
        key("  : / Alt-x   ", "Command palette (run any command by name)"),
        key("  ?           ", "Show this help"),
        key("  q / Esc     ", "Quit / close"),
    ];

    let popup_area = centered_rect(60, 90, area);
    f.render_widget(Clear, popup_area);

    // Borders take two rows; the hint and a spacer take two more.
    let viewport = popup_area.height.saturating_sub(4) as usize;
    let window = scroll.window(help_lines.len(), viewport);
    let overflows = window.len() < help_lines.len();

    let block = popup_block(" Help ", Color::Yellow);
    let inner = block.inner(popup_area);
    f.render_widget(block, popup_area);
    let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).areas(inner);
    f.render_widget(Paragraph::new(help_lines[window].to_vec()), body);
    let more = if overflows { "j/k: scroll   " } else { "" };
    f.render_widget(
        Paragraph::new(vec![Line::from(""), hint(&format!("  {more}q / Esc: close"))]),
        footer,
    );
}

pub fn render_commit_preview(f: &mut Frame, area: Rect, preview: &CommitPreview) {
    let popup_area = centered_rect(90, 85, area);
    f.render_widget(Clear, popup_area);

    // Style only the lines on screen: a commit can be far longer than that.
    // Two more rows hold a blank line and the hint, after the last line.
    let total = preview.lines.len() + 2;
    let viewport = popup_area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = preview
        .scroll
        .window(total, viewport)
        .map(|i| match preview.lines.get(i) {
            Some(line) => Line::styled(line.as_str(), preview_style(line)),
            None if i + 1 == total => hint("  q / Esc to close"),
            None => Line::from(""),
        })
        .collect();

    let block = popup_block(format!(" {} ", preview.title), Color::Yellow);
    f.render_widget(Paragraph::new(lines).block(block), popup_area);
}

fn preview_style(line: &str) -> Style {
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::new().fg(Color::Green)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::new().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::new().fg(Color::Cyan)
    } else if line.starts_with("commit ") || line.starts_with("Author:") || line.starts_with("Date:") {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new()
    }
}

pub fn render_commit_picker(f: &mut Frame, area: Rect, state: &CommitPickerState) {
    let title = match state.mode {
        FixupMode::Fixup  => " Fixup: select target commit ",
        FixupMode::Squash => " Squash: select target commit ",
        FixupMode::Reword => " Reword: select target commit ",
        FixupMode::Drop   => " Drop: select commit to remove ",
    };
    let size = (70, 60);
    let lines = list_lines(
        area, size, &state.commits, state.cursor,
        "  j/k: navigate   Enter: confirm   Esc: cancel",
        |commit, selected| {
            let (hash_style, msg_style) = if selected {
                (
                    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                    Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
                )
            } else {
                (Style::new().fg(Color::DarkGray), Style::new())
            };
            Line::from(vec![
                Span::raw(selection_prefix(selected)),
                Span::styled(format!("{} ", commit.short_hash), hash_style),
                Span::styled(commit.summary.clone(), msg_style),
            ])
        },
    );
    render_popup(f, area, size, popup_block(title, Color::Yellow), lines);
}

pub fn render_stash_list(f: &mut Frame, area: Rect, state: &StashListState) {
    let size = (70, 60);
    let lines = list_lines(
        area, size, &state.stashes, state.cursor,
        "  j/k: navigate   a: apply   p: pop   d: drop   Esc: close",
        |stash, selected| {
            let style = if selected {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            Line::from(Span::styled(
                format!("{}stash@{{{}}}: {}", selection_prefix(selected), stash.index, stash.summary),
                style,
            ))
        },
    );
    render_popup(f, area, size, popup_block(" Stashes ", Color::Magenta), lines);
}

pub fn render_branch_picker(f: &mut Frame, area: Rect, state: &BranchPickerState) {
    let (title, hint_text) = match state.mode {
        BranchPickerMode::Checkout => (" Checkout branch ", "  j/k: navigate   Enter: checkout   Esc: cancel"),
        BranchPickerMode::Delete   => (" Delete branch ", "  j/k: navigate   Enter: delete   Esc: cancel"),
    };
    let size = (60, 60);
    let lines = list_lines(
        area, size, &state.branches, state.cursor, hint_text,
        |branch, selected| {
            let marker = if branch.is_current {
                Span::styled("* ", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD))
            } else {
                Span::raw("  ")
            };
            let name_style = if selected {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else if branch.is_current {
                Style::new().fg(Color::Green)
            } else {
                Style::new()
            };
            Line::from(vec![
                Span::raw(selection_prefix(selected)),
                marker,
                Span::styled(branch.name.clone(), name_style),
            ])
        },
    );
    render_popup(f, area, size, popup_block(title, Color::LightGreen), lines);
}

pub fn render_branch_name_input(f: &mut Frame, area: Rect, state: &BranchNameInputState) {
    let (title, prompt) = match state.mode {
        BranchNameMode::Create => (" New branch name ", format!("  Branch name: {}_", state.input)),
        BranchNameMode::Rename => (" Rename branch ", format!("  Rename '{}' to: {}_", state.original, state.input)),
    };
    render_prompt(f, area, title, prompt, "  Enter: confirm   Esc: cancel");
}

pub fn render_palette(f: &mut Frame, area: Rect, state: &PaletteState) {
    let size = (60, 60);
    let mut lines = list_lines(
        area, size, &state.matches, state.cursor,
        "  ↑/↓: select   Enter: run   Esc: cancel",
        |&index, selected| {
            let command = &COMMANDS[index];
            let name_style = if selected {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            Line::from(vec![
                Span::raw(selection_prefix(selected)),
                Span::styled(format!("{:<34}", command.name), name_style),
                Span::styled(command.keys, Style::new().fg(Color::Cyan)),
            ])
        },
    );
    // The blank first row becomes the query prompt.
    lines[0] = Line::from(vec![
        Span::styled("  : ", Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(format!("{}_", state.query)),
    ]);
    if state.matches.is_empty() {
        lines.insert(1, hint("  no matching command"));
    }
    render_popup(f, area, size, popup_block(" Command palette ", Color::Cyan), lines);
}

pub fn render_log_search(f: &mut Frame, area: Rect, input: &str) {
    render_prompt(f, area, " Search log ", format!("  /{input}_"), "  Enter: keep filter   Esc: cancel");
}

/// Returns a centered rect with the given percentage width/height.
fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    area.centered(Constraint::Percentage(percent_x), Constraint::Percentage(percent_y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn screen(draw: impl FnOnce(&mut Frame)) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(draw).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn commit_preview_scrolls_to_its_last_line_and_hint() {
        let content: String = (0..70_000).map(|i| format!("line {i}\n")).collect();
        let mut preview = CommitPreview::new("title".to_string(), &content);
        let top = screen(|f| render_commit_preview(f, f.area(), &preview));
        assert!(top.contains("line 0 ") && !top.contains("to close"), "{top}");

        preview.scroll.by(isize::MAX);
        let end = screen(|f| render_commit_preview(f, f.area(), &preview));
        assert!(end.contains("line 69999 ") && end.contains("to close"), "{end}");
    }

    #[test]
    fn chord_menus_list_all_their_commands() {
        for prefix in ['c', 'r', 'p', 'z', 'b'] {
            let menu = screen(|f| render_chord_menu(f, f.area(), prefix));
            assert!(chord_commands(prefix).count() > 0);
            for (key, command) in chord_commands(prefix) {
                assert!(menu.contains(&format!("{key}  {}", command.name)), "{menu}");
            }
            assert!(menu.contains("cancel"), "{menu}");
        }
    }
}
