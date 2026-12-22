use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Deref, Range};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime};
use anyhow::Result;
use tui_textarea::TextArea;

use crate::backend::{Backend, BranchInfo, CommitInfo, FileEntry, FileKind, RepoStatus, StashInfo};
use crate::config::Config;
use crate::keybindings::{Command, COMMANDS};
use crate::diff;

#[derive(Debug, Clone, PartialEq)]
pub enum ActiveBuffer {
    Status,
    Log,
    Help,
    Editor,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FixupMode {
    Fixup,
    Squash,
    Reword,
    Drop,
}

/// What saving the commit editor should do.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorIntent {
    Commit,
    Amend,
    /// Rewrite this commit's message and replay the commits after it.
    Reword { hash: String },
}

pub struct CommitPickerState {
    pub commits: Vec<CommitInfo>,
    pub cursor: usize,
    pub mode: FixupMode,
}

pub struct StashListState {
    pub stashes: Vec<StashInfo>,
    pub cursor: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BranchPickerMode {
    Checkout,
    Delete,
}

pub struct BranchPickerState {
    pub branches: Vec<BranchInfo>,
    pub cursor: usize,
    pub mode: BranchPickerMode,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BranchNameMode {
    Create,
    Rename,
}

pub struct BranchNameInputState {
    pub input: String,
    pub mode: BranchNameMode,
    pub original: String,
}

/// Command palette: a query narrowing `COMMANDS` by fuzzy match.
pub struct PaletteState {
    pub query: String,
    pub cursor: usize,
    /// Indices into `COMMANDS` matching `query`, best first.
    pub matches: Vec<usize>,
}

impl PaletteState {
    pub fn new() -> Self {
        let mut state = Self { query: String::new(), cursor: 0, matches: Vec::new() };
        state.refilter();
        state
    }

    /// Whether `needle`'s characters appear in `haystack` in order.
    fn subsequence(needle: &str, haystack: &str) -> bool {
        let mut rest = haystack.chars();
        needle.chars().all(|c| rest.any(|h| h == c))
    }

    pub fn refilter(&mut self) {
        let needle: String = self.query.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
        let haystack = |c: &Command| format!("{} {}", c.name, c.keys).to_lowercase();
        let (mut contiguous, mut scattered) = (Vec::new(), Vec::new());
        for (i, command) in COMMANDS.iter().enumerate() {
            let hay = haystack(command);
            if hay.contains(&self.query.trim().to_lowercase()) {
                contiguous.push(i);
            } else if Self::subsequence(&needle, &hay) {
                scattered.push(i);
            }
        }
        contiguous.append(&mut scattered);
        self.matches = contiguous;
        self.cursor = 0;
    }

    pub fn step(&mut self, delta: isize) {
        let last = self.matches.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
    }

    pub fn selected(&self) -> Option<&'static Command> {
        COMMANDS.get(*self.matches.get(self.cursor)?)
    }
}

/// A push/pull running on a worker thread.
pub struct RemoteJob {
    pub busy: &'static str,
    pub done: &'static str,
    pub failed: &'static str,
    pub rx: Receiver<Result<()>>,
    pub started: Instant,
}

impl RemoteJob {
    /// `busy` prefixed with a spinner frame, suffixed with elapsed seconds.
    pub fn spinner_line(&self) -> String {
        const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        let frame = (self.started.elapsed().as_millis() / 100) as usize % FRAMES.len();
        format!("{} {} {}s", FRAMES[frame], self.busy, self.started.elapsed().as_secs())
    }
}

/// Scroll offset for a popup that may be taller than its viewport.
pub struct Scroll {
    pub offset: u16,
    /// Furthest useful offset; updated by the renderer once it knows the viewport height.
    pub max: std::cell::Cell<u16>,
}

impl Scroll {
    pub fn new() -> Self {
        Self { offset: 0, max: std::cell::Cell::new(u16::MAX) }
    }

    pub fn by(&mut self, lines: i16) {
        self.offset = self.offset.saturating_add_signed(lines).min(self.max.get());
    }

    pub fn reset(&mut self) {
        self.offset = 0;
    }

    /// Record the furthest useful offset for `total` lines in a `viewport`-tall
    /// window. Returns it, so the caller can clamp the offset it draws at.
    pub fn fit(&self, total: usize, viewport: usize) -> u16 {
        let max = total.saturating_sub(viewport).min(u16::MAX as usize) as u16;
        self.max.set(max);
        max
    }
}

pub struct CommitPreview {
    pub title: String,
    pub content: String,
    pub scroll: Scroll,
}

impl CommitPreview {
    pub fn new(title: String, content: String) -> Self {
        Self { title, content, scroll: Scroll::new() }
    }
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
        textarea.set_block(ratatui::widgets::Block::default());
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        // We drive the real terminal cursor ourselves (see ui/editor.rs) so its
        // shape can switch between a block (Normal) and a bar (Insert), like
        // (neo)vim. Disable tui-textarea's own fake highlighted-cell cursor so
        // the two don't overlap.
        textarea.set_cursor_style(ratatui::style::Style::default());
        textarea.set_selection_style(
            ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
        );
        // Position cursor at end of first line (matching original behavior)
        textarea.move_cursor(tui_textarea::CursorMove::End);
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Staged,
    Unstaged,
    Untracked,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Section::Staged => "Staged Changes",
            Section::Unstaged => "Unstaged Changes",
            Section::Untracked => "Untracked Files",
        }
    }
}

/// Key for a file's expanded state and cached diff.
pub type FileKey = (Section, String);

/// What identifies a file's state in the status list: its kind plus the
/// worktree file's mtime and size, so an edit to an already-modified file shows.
type Fingerprint = (FileKind, Option<(SystemTime, u64)>);

type Fingerprints = HashMap<FileKey, Fingerprint>;
type Diffs = HashMap<FileKey, Rc<str>>;

/// How long a file touched outside rugit stays highlighted.
const HIGHLIGHT_FOR: Duration = Duration::from_millis(1500);

fn file_key(section: Section, path: &str) -> FileKey {
    (section, path.to_string())
}

/// One line of a cached diff. Shares the diff text rather than copying it,
/// since every stage/unstage rebuilds the item list.
#[derive(Debug, Clone)]
pub struct DiffText {
    diff: Rc<str>,
    range: Range<usize>,
}

impl Deref for DiffText {
    type Target = str;
    fn deref(&self) -> &str {
        &self.diff[self.range.clone()]
    }
}

#[derive(Debug, Clone)]
pub enum StatusItem {
    Header {
        label: &'static str,
        count: usize,
        section: Section,
    },
    File {
        entry: FileEntry,
        section: Section,
        is_expanded: bool,
    },
    HunkHeader {
        line: DiffText,
        hunk_index: usize,
        file_path: Rc<str>,
        section: Section,
    },
    DiffLine {
        line: DiffText,
        file_path: Rc<str>,
        section: Section,
        hunk_index: usize,
        line_in_hunk: usize,
    },
    UnpushedHeader {
        count: usize,
        upstream: String,
    },
    RecentHeader,
    RecentCommit {
        info: CommitInfo,
    },
    StashHeader {
        count: usize,
    },
    StashEntry {
        info: StashInfo,
    },
    Spacer,
}

impl StatusItem {
    /// Unchanged diff lines: the cursor skips them and they can't be staged.
    fn is_context_line(&self) -> bool {
        matches!(self, StatusItem::DiffLine { line, .. } if !diff::is_change(line))
    }
}

/// Moving a hunk or lines between index and worktree via a patch.
#[derive(Debug, Clone, Copy)]
pub enum PatchOp {
    Stage,
    Unstage,
    Discard,
    /// Revert staged changes from both the index and the worktree.
    DiscardStaged,
}

impl PatchOp {
    /// The section whose cached diff the patch is cut from.
    fn source(self) -> Section {
        match self {
            PatchOp::Stage | PatchOp::Discard => Section::Unstaged,
            PatchOp::Unstage | PatchOp::DiscardStaged => Section::Staged,
        }
    }

    /// The section that receives the change, expanded afterwards.
    fn destination(self) -> Section {
        match self {
            PatchOp::Stage => Section::Staged,
            PatchOp::Unstage | PatchOp::Discard | PatchOp::DiscardStaged => Section::Unstaged,
        }
    }

    /// Whether the patch is applied in reverse (see `diff::lines_patch`).
    fn reverse(self) -> bool {
        !matches!(self, PatchOp::Stage)
    }

    fn verb(self) -> &'static str {
        match self {
            PatchOp::Stage => "Staged",
            PatchOp::Unstage => "Unstaged",
            PatchOp::Discard | PatchOp::DiscardStaged => "Discarded",
        }
    }

    fn apply(self, backend: &dyn Backend, patch: &str) -> Result<()> {
        match self {
            PatchOp::Stage | PatchOp::Unstage => backend.apply_patch(patch, self.reverse()),
            PatchOp::Discard => backend.discard_patch(patch),
            PatchOp::DiscardStaged => backend.discard_staged_patch(patch),
        }
    }
}

/// A selected change line: (file, hunk index, index within the hunk body).
type LineRef = (Rc<str>, usize, usize);

fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

pub struct App {
    pub backend: Box<dyn Backend>,
    pub config: Config,
    pub buffer: ActiveBuffer,
    pub status: RepoStatus,
    pub log: Vec<CommitInfo>,
    /// Selected row of the status buffer, as an index into `items`.
    pub cursor: usize,
    /// Selected row of the log buffer, among the commits matching the filter.
    pub log_cursor: usize,
    pub expanded: HashSet<FileKey>,
    pub diff_cache: Diffs,
    /// State of each listed file as of the last refresh.
    fingerprints: Fingerprints,
    /// Files that changed on disk behind rugit's back, until the instant given.
    highlights: HashMap<FileKey, Instant>,
    /// Diff lines that changed outside rugit, as (hunk index, line in hunk),
    /// per expanded file, until the instant given.
    line_highlights: HashMap<FileKey, (Instant, HashSet<(usize, usize)>)>,
    /// First key of a chord, waiting for the second.
    pub pending_key: Option<char>,
    pub status_msg: Option<String>,
    /// Last failure, shown in red until the next keypress.
    pub error_msg: Option<String>,
    pub commit_preview: Option<CommitPreview>,
    pub help_scroll: Scroll,
    pub palette: Option<PaletteState>,
    /// Push/pull in flight; at most one at a time.
    pub remote_job: Option<RemoteJob>,
    pub should_quit: bool,
    pub recent_commits: Vec<CommitInfo>,
    /// Flat list of visible status items (rebuilt on refresh)
    pub items: Vec<StatusItem>,
    pub editor: Option<EditorState>,
    /// Anchor position when visual mode is active (V key)
    pub visual_anchor: Option<usize>,
    pub commit_picker: Option<CommitPickerState>,
    pub stash_list: Option<StashListState>,
    pub stashes: Vec<StashInfo>,
    pub branch_picker: Option<BranchPickerState>,
    pub branch_name_input: Option<BranchNameInputState>,
    /// Text currently being typed into the log search prompt (Some while typing)
    pub log_search: Option<String>,
    /// Active filter query narrowing the log view; set live while typing and
    /// stays applied after confirming so j/k browse the filtered list.
    pub log_filter: Option<String>,
    /// Indices into `log` matching `log_filter`. Set via `set_log_filter`;
    /// recomputed on change rather than every keystroke and frame.
    log_filtered: Vec<usize>,
}

impl App {
    pub fn new(backend: Box<dyn Backend>, config: Config) -> Result<Self> {
        let mut app = Self {
            backend,
            config,
            buffer: ActiveBuffer::Status,
            status: RepoStatus::default(),
            log: Vec::new(),
            cursor: 0,
            log_cursor: 0,
            expanded: HashSet::new(),
            diff_cache: HashMap::new(),
            fingerprints: HashMap::new(),
            highlights: HashMap::new(),
            line_highlights: HashMap::new(),
            pending_key: None,
            status_msg: None,
            error_msg: None,
            commit_preview: None,
            help_scroll: Scroll::new(),
            palette: None,
            remote_job: None,
            should_quit: false,
            recent_commits: Vec::new(),
            items: Vec::new(),
            editor: None,
            visual_anchor: None,
            commit_picker: None,
            stash_list: None,
            stashes: Vec::new(),
            branch_picker: None,
            branch_name_input: None,
            log_search: None,
            log_filter: None,
            log_filtered: Vec::new(),
        };
        app.refresh()?;
        Ok(app)
    }

    pub fn open_editor(&mut self, editor: EditorState) {
        self.editor = Some(editor);
        self.buffer = ActiveBuffer::Editor;
    }

    /// Inclusive (start, end) of the visual selection, if active.
    pub fn visual_range(&self) -> Option<(usize, usize)> {
        self.visual_anchor
            .map(|anchor| (anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    fn section_entries(&self, section: Section) -> &[FileEntry] {
        match section {
            Section::Staged => &self.status.staged,
            Section::Unstaged => &self.status.unstaged,
            Section::Untracked => &self.status.untracked,
        }
    }

    /// Rebuild the flat items list from current status + expanded set.
    /// Section order matches Magit: Untracked → Unstaged → Staged.
    pub fn rebuild_items(&mut self) {
        let mut items = vec![StatusItem::Spacer];
        // Spacer between sections, but not before the first.
        let begin_section = |items: &mut Vec<StatusItem>| {
            if items.len() > 1 {
                items.push(StatusItem::Spacer);
            }
        };

        for section in [Section::Untracked, Section::Unstaged, Section::Staged] {
            let entries = self.section_entries(section);
            if entries.is_empty() {
                continue;
            }
            begin_section(&mut items);
            items.push(StatusItem::Header { label: section.label(), count: entries.len(), section });
            for entry in entries {
                let key = file_key(section, &entry.path);
                let is_expanded = self.expanded.contains(&key);
                items.push(StatusItem::File { entry: entry.clone(), section, is_expanded });
                if let Some(diff) = self.diff_cache.get(&key).filter(|_| is_expanded) {
                    push_diff_items(&mut items, diff, entry.path.as_str().into(), section);
                }
            }
        }

        if !self.stashes.is_empty() {
            begin_section(&mut items);
            items.push(StatusItem::StashHeader { count: self.stashes.len() });
            items.extend(self.stashes.iter().map(|info| StatusItem::StashEntry { info: info.clone() }));
        }

        if !self.status.unpushed.is_empty() {
            begin_section(&mut items);
            items.push(StatusItem::UnpushedHeader {
                // `unpushed` is capped; show the real total.
                count: self.status.unpushed_total.max(self.status.unpushed.len()),
                upstream: self.status.upstream.clone().unwrap_or_else(|| "upstream".to_string()),
            });
            items.extend(self.status.unpushed.iter().map(|info| StatusItem::RecentCommit { info: info.clone() }));
        }

        if !self.recent_commits.is_empty() {
            begin_section(&mut items);
            items.push(StatusItem::RecentHeader);
            items.extend(self.recent_commits.iter().map(|info| StatusItem::RecentCommit { info: info.clone() }));
        }

        self.items = items;
    }

    /// Keep the cursor on an item, and off a Spacer.
    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
        while self.cursor > 0 && matches!(self.items[self.cursor], StatusItem::Spacer) {
            self.cursor -= 1;
        }
    }

    /// Re-read the repo, including the diffs of expanded files.
    pub fn refresh(&mut self) -> Result<()> {
        self.reload().map(drop)
    }

    /// `refresh`, returning the diffs and fingerprints it replaced.
    fn reload(&mut self) -> Result<(Diffs, Fingerprints)> {
        self.status = self.backend.status()?;
        self.recent_commits = self.backend.log(self.config.recent_limit).unwrap_or_default();
        self.stashes = self.backend.stash_list().unwrap_or_default();

        let fingerprints = self.fingerprint_entries();
        let old_fingerprints = std::mem::replace(&mut self.fingerprints, fingerprints);

        // Cached diffs may be stale, and files may have left their section.
        let old_diffs = std::mem::take(&mut self.diff_cache);
        for key in std::mem::take(&mut self.expanded) {
            if !self.fingerprints.contains_key(&key) {
                continue;
            }
            if let Ok(diff) = self.backend.diff_file(&key.1, key.0 == Section::Staged) {
                self.diff_cache.insert(key.clone(), diff.into());
                self.expanded.insert(key);
            }
        }

        self.rebuild_items();
        self.clamp_cursor();
        Ok((old_diffs, old_fingerprints))
    }

    fn fingerprint_entries(&self) -> Fingerprints {
        let root = self.backend.repo_root();
        [Section::Untracked, Section::Unstaged, Section::Staged]
            .into_iter()
            .flat_map(|section| self.section_entries(section).iter().map(move |e| (section, e)))
            .map(|(section, entry)| {
                let meta = std::fs::metadata(root.join(&entry.path)).ok();
                let stamp = meta.and_then(|m| Some((m.modified().ok()?, m.len())));
                (file_key(section, &entry.path), (entry.kind.clone(), stamp))
            })
            .collect()
    }

    /// Whether `key` changed outside rugit recently enough to still flag.
    pub fn is_highlighted(&self, section: Section, path: &str) -> bool {
        self.highlights
            .get(&file_key(section, path))
            .is_some_and(|until| Instant::now() < *until)
    }

    /// Whether a diff line was added or removed outside rugit moments ago.
    pub fn is_line_highlighted(&self, section: Section, path: &str, hunk_index: usize, line_in_hunk: usize) -> bool {
        self.line_highlights
            .get(&file_key(section, path))
            .is_some_and(|(until, lines)| Instant::now() < *until && lines.contains(&(hunk_index, line_in_hunk)))
    }

    /// Drop expired highlights. Returns whether any were removed (redraw needed).
    pub fn expire_highlights(&mut self) -> bool {
        let now = Instant::now();
        let before = self.highlights.len() + self.line_highlights.len();
        self.highlights.retain(|_, until| now < *until);
        self.line_highlights.retain(|_, (until, _)| now < *until);
        self.highlights.len() + self.line_highlights.len() != before
    }

    /// Whether a background refresh would be safe: it rebuilds the item list,
    /// so it must not run under a half-finished selection, popup or editor.
    pub fn can_auto_refresh(&self) -> bool {
        self.buffer == ActiveBuffer::Status
            && self.editor.is_none()
            && self.visual_anchor.is_none()
            && self.pending_key.is_none()
            && self.commit_preview.is_none()
            && self.commit_picker.is_none()
            && self.stash_list.is_none()
            && self.branch_picker.is_none()
            && self.branch_name_input.is_none()
            && self.palette.is_none()
    }

    /// Re-read the repo after it changed on disk, keeping expanded diffs
    /// current and the cursor on the same item where it still exists.
    pub fn auto_refresh(&mut self) -> Result<()> {
        let anchor = self.items.get(self.cursor).cloned();
        let (old_diffs, old_fingerprints) = self.reload()?;

        let until = Instant::now() + HIGHLIGHT_FOR;
        for (key, diff) in &self.diff_cache {
            let Some(old) = old_diffs.get(key) else { continue };
            let lines = changed_diff_lines(old, diff);
            if !lines.is_empty() {
                self.line_highlights.insert(key.clone(), (until, lines));
            }
        }
        for (key, fingerprint) in &self.fingerprints {
            if old_fingerprints.get(key) != Some(fingerprint) {
                self.highlights.insert(key.clone(), until);
            }
        }
        if let Some(anchor) = anchor {
            self.restore_cursor(&anchor);
        }
        Ok(())
    }

    /// Put the cursor back on the item equal to `anchor`, else on its file.
    fn restore_cursor(&mut self, anchor: &StatusItem) {
        use StatusItem::*;
        let same = |item: &StatusItem| match (anchor, item) {
            (Header { section: a, .. }, Header { section: b, .. }) => a == b,
            (File { entry: a, section: sa, .. }, File { entry: b, section: sb, .. }) => a.path == b.path && sa == sb,
            (
                HunkHeader { file_path: a, hunk_index: ha, section: sa, .. },
                HunkHeader { file_path: b, hunk_index: hb, section: sb, .. },
            ) => a == b && ha == hb && sa == sb,
            (
                DiffLine { file_path: a, hunk_index: ha, line_in_hunk: la, section: sa, .. },
                DiffLine { file_path: b, hunk_index: hb, line_in_hunk: lb, section: sb, .. },
            ) => a == b && ha == hb && la == lb && sa == sb,
            (RecentCommit { info: a }, RecentCommit { info: b }) => a.short_hash == b.short_hash,
            (StashEntry { info: a }, StashEntry { info: b }) => a.index == b.index,
            (UnpushedHeader { .. }, UnpushedHeader { .. }) | (RecentHeader, RecentHeader) | (StashHeader { .. }, StashHeader { .. }) => true,
            _ => false,
        };
        let file_of = |item: &StatusItem| match item {
            HunkHeader { file_path, section, .. } | DiffLine { file_path, section, .. } => Some((file_path.clone(), *section)),
            _ => None,
        };
        let found = self.items.iter().position(same).or_else(|| {
            let (path, section) = file_of(anchor)?;
            self.items.iter().position(|item| {
                matches!(item, File { entry, section: s, .. } if *entry.path == *path && *s == section)
            })
        });
        if let Some(i) = found {
            self.cursor = i;
        }
        self.clamp_cursor();
    }

    /// Nearest item at or before `i` that isn't a context line; item 0 always counts.
    fn selectable_at_or_before(&self, i: usize) -> usize {
        (1..=i)
            .rev()
            .find(|&j| !self.items[j].is_context_line())
            .unwrap_or(0)
    }

    pub fn move_down(&mut self) {
        match self.buffer {
            ActiveBuffer::Status => {
                if let Some(next) = (self.cursor + 1..self.items.len()).find(|&i| !self.items[i].is_context_line()) {
                    self.cursor = next;
                }
            }
            ActiveBuffer::Log if self.log_cursor + 1 < self.log_visible_len() => self.log_cursor += 1,
            _ => {}
        }
    }

    pub fn move_up(&mut self) {
        match self.buffer {
            ActiveBuffer::Status if self.cursor > 0 => {
                self.cursor = self.selectable_at_or_before(self.cursor - 1);
            }
            ActiveBuffer::Log => self.log_cursor = self.log_cursor.saturating_sub(1),
            _ => {}
        }
    }

    pub fn move_page_down(&mut self, amount: usize) {
        match self.buffer {
            ActiveBuffer::Status if !self.items.is_empty() => {
                let target = (self.cursor + amount).min(self.items.len() - 1);
                let selectable = |&i: &usize| !self.items[i].is_context_line();
                // Past a run of context lines at the end, fall back to the last
                // selectable item between the cursor and the target.
                self.cursor = (target..self.items.len())
                    .find(selectable)
                    .or_else(|| (self.cursor + 1..=target).rev().find(selectable))
                    .unwrap_or(self.cursor);
            }
            ActiveBuffer::Log => {
                self.log_cursor = (self.log_cursor + amount).min(self.log_visible_len().saturating_sub(1));
            }
            _ => {}
        }
    }

    pub fn move_page_up(&mut self, amount: usize) {
        match self.buffer {
            ActiveBuffer::Status if !self.items.is_empty() => {
                self.cursor = self.selectable_at_or_before(self.cursor.saturating_sub(amount));
            }
            ActiveBuffer::Log => self.log_cursor = self.log_cursor.saturating_sub(amount),
            _ => {}
        }
    }

    /// Refresh status and diffs for `paths` after a stage/unstage operation.
    /// `destination` is the section that just received the change — it is always
    /// expanded and re-fetched so the user can see the result immediately.
    /// The other section is re-fetched only if it was already expanded.
    fn refresh_file_diffs(&mut self, paths: &[&str], destination: Section) -> Result<()> {
        for path in paths {
            self.diff_cache.remove(&file_key(Section::Staged, path));
            self.diff_cache.remove(&file_key(Section::Unstaged, path));
        }

        // Only the index/worktree moved; no need to re-walk the commit list.
        self.status = self.backend.status()?;
        self.fingerprints = self.fingerprint_entries();

        for path in paths {
            for section in [Section::Staged, Section::Unstaged] {
                self.refetch_diff(section, path, destination);
            }
        }

        self.rebuild_items();
        self.clamp_cursor();
        Ok(())
    }

    fn refetch_diff(&mut self, section: Section, path: &str, destination: Section) {
        let key = file_key(section, path);
        if !self.section_entries(section).iter().any(|e| e.path == path) {
            self.expanded.remove(&key);
            return;
        }
        if section == destination || self.expanded.contains(&key) {
            if let Ok(diff) = self.backend.diff_file(path, section == Section::Staged) {
                self.diff_cache.insert(key.clone(), diff.into());
            }
            self.expanded.insert(key);
        }
    }

    /// Apply `op` to one hunk, cut from the cached diff of its source section.
    fn apply_hunk(&mut self, op: PatchOp, file_path: &str, hunk_index: usize) -> Result<()> {
        let Some(diff) = self.diff_cache.get(&file_key(op.source(), file_path)).cloned() else {
            return Ok(());
        };
        if let Some(patch) = diff::hunk_patch(&diff, hunk_index, op.reverse()) {
            op.apply(self.backend.as_ref(), &patch)?;
            self.refresh_file_diffs(&[file_path], op.destination())?;
            self.status_msg = Some(format!("{} hunk {}", op.verb(), hunk_index + 1));
        }
        Ok(())
    }

    /// Apply `op` to the given change lines, one patch per (file, hunk).
    /// Returns how many lines were applied.
    fn apply_lines(&mut self, op: PatchOp, lines: &[LineRef]) -> Result<usize> {
        let mut groups: BTreeMap<(Rc<str>, usize), HashSet<usize>> = BTreeMap::new();
        for (file, hunk, line) in lines {
            groups.entry((file.clone(), *hunk)).or_default().insert(*line);
        }

        let mut applied = 0;
        // Bottom hunk first, so the line numbers of those above still hold.
        for ((file_path, hunk_index), line_indices) in groups.iter().rev() {
            let Some(diff) = self.diff_cache.get(&file_key(op.source(), file_path)).cloned() else {
                continue;
            };
            if let Some(patch) = diff::lines_patch(&diff, *hunk_index, line_indices, op.reverse()) {
                op.apply(self.backend.as_ref(), &patch)?;
                applied += line_indices.len();
            }
        }

        let mut files: Vec<&str> = groups.keys().map(|(file, _)| &**file).collect();
        files.dedup(); // already sorted
        if !files.is_empty() {
            self.refresh_file_diffs(&files, op.destination())?;
        }
        Ok(applied)
    }

    /// Apply `op` to the hunk or change line under the cursor. Other items,
    /// and items not in `op`'s source section, are ignored.
    fn apply_at_cursor(&mut self, op: PatchOp, item: StatusItem) -> Result<()> {
        match item {
            StatusItem::HunkHeader { hunk_index, file_path, section, .. } if section == op.source() => {
                self.apply_hunk(op, &file_path, hunk_index)
            }
            StatusItem::DiffLine { line, file_path, section, hunk_index, line_in_hunk }
                if section == op.source() && diff::is_change(&line) =>
            {
                if self.apply_lines(op, &[(file_path, hunk_index, line_in_hunk)])? > 0 {
                    self.status_msg = Some(format!("{} line", op.verb()));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Change lines of `section` among items `start..=end`.
    fn visual_change_lines(&self, start: usize, end: usize, section: Section) -> Vec<LineRef> {
        self.items
            .iter()
            .take(end + 1)
            .skip(start)
            .filter_map(|item| match item {
                StatusItem::DiffLine { line, file_path, section: s, hunk_index, line_in_hunk }
                    if *s == section && diff::is_change(line) =>
                {
                    Some((file_path.clone(), *hunk_index, *line_in_hunk))
                }
                _ => None,
            })
            .collect()
    }

    /// Apply `op` to every change line in the visual selection, then leave visual mode.
    pub fn apply_visual_selection(&mut self, op: PatchOp) -> Result<()> {
        let Some((start, end)) = self.visual_range() else { return Ok(()) };
        self.visual_anchor = None;

        let lines = self.visual_change_lines(start, end, op.source());
        let mut applied = 0;
        if !lines.is_empty() {
            applied += self.apply_lines(op, &lines)?;
        }
        // Discard also covers staged lines, which need the index patched too.
        if matches!(op, PatchOp::Discard) {
            let staged = self.visual_change_lines(start, end, Section::Staged);
            if !staged.is_empty() {
                applied += self.apply_lines(PatchOp::DiscardStaged, &staged)?;
            }
        }
        if applied == 0 {
            return Ok(());
        }
        self.status_msg = Some(format!("{} {applied} line(s)", op.verb()));
        Ok(())
    }

    pub fn stage_at_cursor(&mut self) -> Result<()> {
        let Some(item) = self.items.get(self.cursor).cloned() else { return Ok(()) };
        match item {
            StatusItem::File { entry, section: Section::Staged, .. } => {
                self.status_msg = Some(format!("{} is already staged", entry.path));
            }
            StatusItem::File { entry, .. } => {
                self.backend.stage_file(&entry.path)?;
                self.refresh_file_diffs(&[&entry.path], Section::Staged)?;
                self.status_msg = Some(format!("Staged: {}", entry.path));
            }
            StatusItem::Header { section: section @ (Section::Unstaged | Section::Untracked), .. } => {
                let paths: Vec<String> = self.section_entries(section).iter().map(|e| e.path.clone()).collect();
                self.backend.stage_files(&paths)?;
                self.refresh()?;
                self.status_msg = Some(match section {
                    Section::Untracked => "Staged all untracked files",
                    _ => "Staged all unstaged changes",
                }.to_string());
            }
            item => self.apply_at_cursor(PatchOp::Stage, item)?,
        }
        Ok(())
    }

    pub fn unstage_at_cursor(&mut self) -> Result<()> {
        let Some(item) = self.items.get(self.cursor).cloned() else { return Ok(()) };
        match item {
            StatusItem::File { entry, section: Section::Staged, .. } => {
                self.backend.unstage_file(&entry.path)?;
                self.refresh_file_diffs(&[&entry.path], Section::Unstaged)?;
                self.status_msg = Some(format!("Unstaged: {}", entry.path));
            }
            StatusItem::Header { section: Section::Staged, .. } => self.unstage_all()?,
            item => self.apply_at_cursor(PatchOp::Unstage, item)?,
        }
        Ok(())
    }

    pub fn discard_at_cursor(&mut self) -> Result<()> {
        let Some(item) = self.items.get(self.cursor).cloned() else { return Ok(()) };
        match item {
            StatusItem::File { entry, section: Section::Untracked, .. } => {
                remove_path(&self.backend.repo_root().join(&entry.path))?;
                self.refresh()?;
                self.status_msg = Some(format!("Deleted: {}", entry.path));
            }
            StatusItem::File { entry, section, .. } => {
                if section == Section::Staged {
                    self.backend.discard_staged_file(&entry.path)?;
                } else {
                    self.backend.discard_file(&entry.path)?;
                }
                self.refresh()?;
                self.status_msg = Some(format!("Discarded: {}", entry.path));
            }
            StatusItem::Header { section: Section::Untracked, .. } => {
                let root = self.backend.repo_root();
                for entry in &self.status.untracked {
                    remove_path(&root.join(&entry.path))?;
                }
                self.refresh()?;
                self.status_msg = Some("Deleted all untracked files".to_string());
            }
            StatusItem::Header { section, .. } => {
                if section == Section::Staged {
                    self.backend.discard_all_staged()?;
                } else {
                    self.backend.discard_all_unstaged()?;
                }
                self.refresh()?;
                self.status_msg = Some(format!(
                    "Discarded all {} changes",
                    if section == Section::Staged { "staged" } else { "unstaged" }
                ));
            }
            StatusItem::HunkHeader { section, .. } | StatusItem::DiffLine { section, .. } => {
                let op = if section == Section::Staged { PatchOp::DiscardStaged } else { PatchOp::Discard };
                self.apply_at_cursor(op, item)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn stage_all(&mut self) -> Result<()> {
        self.backend.stage_all()?;
        self.refresh()?;
        self.status_msg = Some("Staged all changes".to_string());
        Ok(())
    }

    pub fn unstage_all(&mut self) -> Result<()> {
        self.backend.unstage_all()?;
        self.refresh()?;
        self.status_msg = Some("Unstaged all changes".to_string());
        Ok(())
    }

    /// Show or hide the diff of the file under the cursor. Untracked files
    /// have no diff against the index, so they don't expand.
    pub fn toggle_expand_at_cursor(&mut self) {
        let Some(StatusItem::File { entry, section, .. }) = self.items.get(self.cursor) else { return };
        if *section == Section::Untracked {
            return;
        }
        let key = file_key(*section, &entry.path);
        if !self.expanded.remove(&key) {
            if !self.diff_cache.contains_key(&key) {
                match self.backend.diff_file(&key.1, key.0 == Section::Staged) {
                    Ok(diff) => { self.diff_cache.insert(key.clone(), diff.into()); }
                    Err(e) => {
                        self.status_msg = Some(format!("Diff error: {e}"));
                        return;
                    }
                }
            }
            self.expanded.insert(key);
        }
        self.rebuild_items();
    }

    /// (Re-)read the log, keeping the filter and, where possible, the cursor.
    pub fn load_log(&mut self) -> Result<()> {
        self.log = self.backend.log(self.config.log_limit)?;
        self.rebuild_log_filter();
        self.log_cursor = self.log_cursor.min(self.log_visible_len().saturating_sub(1));
        Ok(())
    }

    /// Set or clear the log filter, recomputing the match list and moving
    /// the cursor back to the top.
    pub fn set_log_filter(&mut self, filter: Option<String>) {
        self.log_filter = filter;
        self.rebuild_log_filter();
        self.log_cursor = 0;
    }

    /// Match on hash/author/summary, case-insensitive.
    fn rebuild_log_filter(&mut self) {
        self.log_filtered = match self.log_filter.as_deref() {
            Some(query) if !query.is_empty() => {
                let query = query.to_lowercase();
                self.log
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| {
                        c.summary.to_lowercase().contains(&query)
                            || c.author.to_lowercase().contains(&query)
                            || c.short_hash.to_lowercase().contains(&query)
                    })
                    .map(|(i, _)| i)
                    .collect()
            }
            _ => (0..self.log.len()).collect(),
        };
    }

    /// Number of commits currently visible in the log buffer.
    pub fn log_visible_len(&self) -> usize {
        self.log_filtered.len()
    }

    /// The commit under the cursor, in the log or in a commit list of the status buffer.
    pub fn selected_commit(&self) -> Option<&CommitInfo> {
        if self.buffer == ActiveBuffer::Log {
            return self.log.get(*self.log_filtered.get(self.log_cursor)?);
        }
        match self.items.get(self.cursor)? {
            StatusItem::RecentCommit { info } => Some(info),
            _ => None,
        }
    }

    /// The commits currently visible in the log buffer, in display order.
    pub fn log_visible(&self) -> impl Iterator<Item = &CommitInfo> + '_ {
        self.log_filtered.iter().filter_map(move |&i| self.log.get(i))
    }
}

/// Added/removed lines of `new` that aren't in `old`, as (hunk index, line in
/// hunk) — the same coordinates `push_diff_items` gives `DiffLine`s.
fn changed_diff_lines(old: &str, new: &str) -> HashSet<(usize, usize)> {
    use similar::{ChangeTag, TextDiff};

    // Coordinates of each line of `new`; None outside a hunk body.
    let mut coords = Vec::new();
    let mut hunk_index: Option<usize> = None;
    let mut line_in_hunk = 0;
    for line in new.lines() {
        if line.starts_with("@@") {
            hunk_index = Some(hunk_index.map_or(0, |i| i + 1));
            line_in_hunk = 0;
            coords.push(None);
        } else if let Some(h) = hunk_index {
            coords.push(diff::is_change(line).then_some((h, line_in_hunk)));
            line_in_hunk += 1;
        } else {
            coords.push(None);
        }
    }

    TextDiff::from_lines(old, new)
        .iter_all_changes()
        .filter(|change| change.tag() == ChangeTag::Insert)
        .filter_map(|change| coords.get(change.new_index()?).copied().flatten())
        .collect()
}

/// Push a hunk header or diff line item for each line of `diff`. Lines
/// before the first hunk (the file header) are skipped.
fn push_diff_items(items: &mut Vec<StatusItem>, diff: &Rc<str>, file_path: Rc<str>, section: Section) {
    let mut hunk_index: Option<usize> = None;
    let mut line_in_hunk = 0;
    let mut start = 0;
    for raw in diff.split_inclusive('\n') {
        // Same line ending handling as `str::lines`.
        let text = raw.strip_suffix('\n').map_or(raw, |l| l.strip_suffix('\r').unwrap_or(l));
        let end = start + text.len();
        let line = DiffText { diff: diff.clone(), range: start..end };
        start += raw.len();

        if line.starts_with("@@") {
            let index = hunk_index.map_or(0, |i| i + 1);
            hunk_index = Some(index);
            line_in_hunk = 0;
            items.push(StatusItem::HunkHeader { line, hunk_index: index, file_path: file_path.clone(), section });
        } else if let Some(hunk_index) = hunk_index {
            items.push(StatusItem::DiffLine { line, file_path: file_path.clone(), section, hunk_index, line_in_hunk });
            line_in_hunk += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{App, PatchOp, Section, StatusItem};
    use crate::backend::git::tests::TestRepo;
    use crate::config::Config;
    use std::fs;

    /// A repo where `f` changed on lines 1 and 3 (one hunk), with the diff
    /// expanded and the cursor on its file line.
    fn app_with_expanded_diff() -> (TestRepo, App) {
        let repo = TestRepo::new();
        repo.commit("f", "a\nb\nc\n", "base");
        fs::write(repo.path.join("f"), "A\nb\nC\n").unwrap();
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { section: Section::Unstaged, .. }));
        app.toggle_expand_at_cursor();
        (repo, app)
    }

    fn find(app: &App, pred: impl Fn(&StatusItem) -> bool) -> usize {
        app.items.iter().position(pred).expect("item not found")
    }

    fn diff_line(app: &App, text: &str) -> usize {
        find(app, |item| matches!(item, StatusItem::DiffLine { line, .. } if &**line == text))
    }

    #[test]
    fn cursor_skips_context_lines() {
        let (_repo, mut app) = app_with_expanded_diff();
        app.cursor = diff_line(&app, "+A");
        app.move_down();
        assert_eq!(app.cursor, diff_line(&app, "-c"), "should skip \" b\"");
        app.move_up();
        assert_eq!(app.cursor, diff_line(&app, "+A"));
    }

    #[test]
    fn auto_refresh_picks_up_external_edit_and_keeps_cursor() {
        let (repo, mut app) = app_with_expanded_diff();
        app.cursor = diff_line(&app, "-c");

        // Edited outside rugit: line 3 becomes "D" instead of "C".
        fs::write(repo.path.join("f"), "A\nb\nD\n").unwrap();
        app.auto_refresh().unwrap();

        assert!(app.items.iter().any(|item| matches!(item, StatusItem::DiffLine { line, .. } if &**line == "+D")));
        assert!(!app.items.iter().any(|item| matches!(item, StatusItem::DiffLine { line, .. } if &**line == "+C")));
        assert_eq!(app.cursor, diff_line(&app, "-c"), "cursor stays on the same diff line");
    }

    #[test]
    fn auto_refresh_highlights_only_what_changed_outside() {
        let (repo, mut app) = app_with_expanded_diff();

        // Nothing happened yet: a no-op refresh flags nothing.
        app.auto_refresh().unwrap();
        assert!(!app.is_highlighted(Section::Unstaged, "f"));

        // New file appears, and the already-modified one is edited again.
        fs::write(repo.path.join("g"), "new").unwrap();
        fs::write(repo.path.join("f"), "A\nb\nCC\n").unwrap();
        app.auto_refresh().unwrap();
        assert!(app.is_highlighted(Section::Untracked, "g"));
        assert!(app.is_highlighted(Section::Unstaged, "f"));

        // Only the diff line that changed is flagged, not its untouched neighbours.
        let flagged = |app: &App, text: &str| match &app.items[diff_line(app, text)] {
            StatusItem::DiffLine { section, file_path, hunk_index, line_in_hunk, .. } => {
                app.is_line_highlighted(*section, file_path, *hunk_index, *line_in_hunk)
            }
            _ => unreachable!(),
        };
        assert!(flagged(&app, "+CC"));
        assert!(!flagged(&app, "+A"));
        assert!(!flagged(&app, "-c"));

        // Highlights fade.
        for until in app.highlights.values_mut() {
            *until = std::time::Instant::now();
        }
        for (until, _) in app.line_highlights.values_mut() {
            *until = std::time::Instant::now();
        }
        assert!(app.expire_highlights());
        assert!(!app.is_highlighted(Section::Untracked, "g"));
        assert!(!flagged(&app, "+CC"));
    }

    #[test]
    fn auto_refresh_collapses_files_that_left_the_status() {
        let (repo, mut app) = app_with_expanded_diff();
        fs::write(repo.path.join("f"), "a\nb\nc\n").unwrap();
        app.auto_refresh().unwrap();

        assert!(app.expanded.is_empty());
        assert!(!app.items.iter().any(|item| matches!(item, StatusItem::File { .. })));
    }

    #[test]
    fn visual_selection_stages_only_selected_lines() {
        let (repo, mut app) = app_with_expanded_diff();
        app.visual_anchor = Some(diff_line(&app, "-a"));
        app.cursor = diff_line(&app, "+A");

        app.apply_visual_selection(PatchOp::Stage).unwrap();

        assert_eq!(repo.stdout(&["show", ":f"]), "A\nb\nc\n");
        assert_eq!(app.status_msg.as_deref(), Some("Staged 2 line(s)"));
        assert!(app.visual_anchor.is_none());
        // The staged side is expanded to show the result.
        assert!(app.expanded.contains(&(Section::Staged, "f".to_string())));
    }

    fn app_with_staged_diff() -> (TestRepo, App) {
        let repo = TestRepo::new();
        repo.commit("f", "a\nb\nc\n", "base");
        fs::write(repo.path.join("f"), "A\nb\nC\n").unwrap();
        repo.stdout(&["add", "f"]);
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { section: Section::Staged, .. }));
        app.toggle_expand_at_cursor();
        (repo, app)
    }

    #[test]
    fn visual_selection_unstages_staged_lines() {
        let (repo, mut app) = app_with_staged_diff();
        app.visual_anchor = Some(diff_line(&app, "-a"));
        app.cursor = diff_line(&app, "+A");
        app.apply_visual_selection(PatchOp::Unstage).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\nC\n");
    }

    #[test]
    fn visual_selection_discards_staged_lines() {
        let (repo, mut app) = app_with_staged_diff();
        app.visual_anchor = Some(diff_line(&app, "-a"));
        app.cursor = diff_line(&app, "+A");
        app.apply_visual_selection(PatchOp::Discard).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\nC\n");
        assert_eq!(fs::read_to_string(repo.path.join("f")).unwrap(), "a\nb\nC\n");
    }

    #[test]
    fn visual_selection_unstages_lines_of_new_file() {
        let repo = TestRepo::new();
        repo.commit("f", "a\n", "base");
        fs::write(repo.path.join("g"), "1\n2\n3\n").unwrap();
        repo.stdout(&["add", "g"]);
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { section: Section::Staged, .. }));
        app.toggle_expand_at_cursor();
        app.visual_anchor = Some(diff_line(&app, "+2"));
        app.cursor = diff_line(&app, "+3");
        app.apply_visual_selection(PatchOp::Unstage).unwrap();
        assert!(app.error_msg.is_none());
        assert_eq!(repo.stdout(&["show", ":g"]), "1\n");
    }

    #[test]
    fn discarding_staged_line_of_new_file() {
        let repo = TestRepo::new();
        repo.commit("f", "a\n", "base");
        fs::write(repo.path.join("g"), "1\n2\n").unwrap();
        repo.stdout(&["add", "g"]);
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { section: Section::Staged, .. }));
        app.toggle_expand_at_cursor();
        app.cursor = diff_line(&app, "+1");
        app.discard_at_cursor().unwrap();
        assert_eq!(fs::read_to_string(repo.path.join("g")).unwrap(), "2\n");
        assert_eq!(repo.stdout(&["show", ":g"]), "2\n");
    }

    #[test]
    fn stage_then_unstage_single_line_at_cursor() {
        let (repo, mut app) = app_with_expanded_diff();
        app.cursor = diff_line(&app, "+C");
        app.stage_at_cursor().unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\nc\nC\n");

        app.cursor = find(&app, |item| {
            matches!(item, StatusItem::DiffLine { line, section: Section::Staged, .. } if &**line == "+C")
        });
        app.unstage_at_cursor().unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), "a\nb\nc\n");
    }

    /// Stages the change `line` (a unique diff line) sits in, by its hunk header.
    fn stage_hunk_containing(app: &mut App, line: &str) {
        let i = diff_line(app, line);
        app.cursor = (0..i).rev().find(|&j| matches!(app.items[j], StatusItem::HunkHeader { .. })).unwrap();
        app.stage_at_cursor().unwrap();
    }

    /// 60 identical lines, so a patch applies cleanly at any offset, with
    /// lines added at the top and after line 30.
    fn app_with_repetitive_file() -> (TestRepo, App) {
        let repo = TestRepo::new();
        repo.commit("f", &"x\n".repeat(60), "base");
        let body = format!("t1\nt2\nt3\n{}mid\n{}", "x\n".repeat(30), "x\n".repeat(30));
        fs::write(repo.path.join("f"), body).unwrap();
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { .. }));
        app.toggle_expand_at_cursor();
        (repo, app)
    }

    #[test]
    fn staging_a_later_hunk_puts_it_at_the_right_line() {
        let expected = format!("{}mid\n{}", "x\n".repeat(30), "x\n".repeat(30));

        let (repo, mut app) = app_with_repetitive_file();
        stage_hunk_containing(&mut app, "+mid");
        assert_eq!(repo.stdout(&["show", ":f"]), expected, "whole hunk");

        let (repo, mut app) = app_with_repetitive_file();
        app.cursor = diff_line(&app, "+mid");
        app.stage_at_cursor().unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), expected, "single line");
    }

    #[test]
    fn visual_selection_across_hunks_puts_each_at_the_right_line() {
        let (repo, mut app) = app_with_repetitive_file();
        app.visual_anchor = Some(diff_line(&app, "+t1"));
        app.cursor = diff_line(&app, "+mid");
        app.apply_visual_selection(PatchOp::Stage).unwrap();
        assert_eq!(repo.stdout(&["show", ":f"]), fs::read_to_string(repo.path.join("f")).unwrap());
    }

    #[test]
    fn stages_a_hunk_of_a_crlf_file() {
        let repo = TestRepo::new();
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.commit("f", "a\r\nb\r\nc\r\n", "base");
        fs::write(repo.path.join("f"), "a\r\nB\r\nc\r\n").unwrap();
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { .. }));
        app.toggle_expand_at_cursor();
        stage_hunk_containing(&mut app, "+B");
        assert_eq!(repo.stdout(&["show", ":f"]), "a\r\nB\r\nc\r\n");
    }

    #[test]
    fn staging_inside_rugit_is_not_flagged_as_an_outside_change() {
        let (_repo, mut app) = app_with_expanded_diff();
        app.stage_at_cursor().unwrap();
        app.auto_refresh().unwrap();
        assert!(!app.is_highlighted(Section::Staged, "f"));
    }

    #[test]
    fn manual_refresh_updates_expanded_diffs() {
        let (repo, mut app) = app_with_expanded_diff();
        fs::write(repo.path.join("f"), "A\nb\nD\n").unwrap();
        app.refresh().unwrap();
        diff_line(&app, "+D");
    }

    #[test]
    fn glob_characters_in_a_path_match_only_that_file() {
        let repo = TestRepo::new();
        repo.commit("[id].tsx", "a\n", "one");
        repo.commit("i.tsx", "a\n", "two");
        fs::write(repo.path.join("[id].tsx"), "b\n").unwrap();
        fs::write(repo.path.join("i.tsx"), "keep\n").unwrap();
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { entry, .. } if entry.path == "[id].tsx"));
        app.toggle_expand_at_cursor();
        assert!(!app.items.iter().any(|i| matches!(i, StatusItem::DiffLine { line, .. } if &**line == "+keep")), "diff");

        app.discard_at_cursor().unwrap();
        assert_eq!(fs::read_to_string(repo.path.join("i.tsx")).unwrap(), "keep\n", "discard");
    }

    #[test]
    #[cfg(unix)]
    fn stages_a_dangling_symlink() {
        let repo = TestRepo::new();
        repo.commit("f", "a\n", "base");
        std::os::unix::fs::symlink("missing", repo.path.join("link")).unwrap();
        let mut app = App::new(Box::new(repo.backend()), Config::default()).unwrap();
        app.cursor = find(&app, |item| matches!(item, StatusItem::File { .. }));
        app.stage_at_cursor().unwrap();
        assert_eq!(repo.stdout(&["show", ":link"]), "missing");
    }

    #[test]
    fn discarding_a_hunk_restores_the_file() {
        let (repo, mut app) = app_with_expanded_diff();
        app.cursor = find(&app, |item| matches!(item, StatusItem::HunkHeader { .. }));
        app.discard_at_cursor().unwrap();
        assert_eq!(fs::read_to_string(repo.path.join("f")).unwrap(), "a\nb\nc\n");
        assert!(app.status.unstaged.is_empty());
    }
}

#[cfg(test)]
mod palette_tests {
    use super::PaletteState;
    use crate::keybindings::Action;

    fn type_query(query: &str) -> PaletteState {
        let mut palette = PaletteState::new();
        palette.query = query.to_string();
        palette.refilter();
        palette
    }

    #[test]
    fn empty_query_lists_everything() {
        assert_eq!(type_query("").matches.len(), crate::keybindings::COMMANDS.len());
    }

    #[test]
    fn substring_beats_scattered_match() {
        let palette = type_query("amend");
        assert_eq!(palette.selected().map(|c| c.action), Some(Action::CommitAmendConfirm));
    }

    #[test]
    fn matches_by_keys_and_fuzzily() {
        assert_eq!(type_query("z l").selected().map(|c| c.action), Some(Action::StashList));
        assert!(type_query("frcpsh").selected().is_some_and(|c| c.action == Action::PushForce));
        assert!(type_query("zzzzqq").selected().is_none());
    }
}
