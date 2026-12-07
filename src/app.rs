//! Main application state and orchestration.

use eframe::egui;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::about::{self, AboutState};
use crate::activity_bar;
use crate::agent_panel::AgentPanel;
use crate::agent_settings::AgentSettings;
use crate::blame::{self, Blame};
use crate::bookmarks::Bookmarks;
use crate::brackets;
use crate::file_browser::{self, Explorer, ExplorerAction};
use crate::file_ops;
use crate::git::FileChange;
use crate::diff_view::{Against, DiffViewAction, DiffViewUi};
use crate::drop;
use crate::git_graph::{self, GitGraphUi};
use crate::git_worker::{Base, GitState};
use crate::editor_view::{self, FoldOutput, render_editor_with, text_content_exceeds_highlight_limit};
#[cfg(test)]
use crate::editor_view::render_editor;
use crate::highlighter::{DocumentHighlightCache, Language, SyntaxHighlighter};
use crate::history::{Entry, EntryKind, History};
use crate::line_ops;
use crate::i18n::{self, I18n};
use crate::layout_cache::LayoutCache;
use crate::line_diff::LineMarks;
use crate::markdown_preview::{MarkdownPreview, ScrollPos, ScrollSync};
use crate::modals::{self, ModalResponse, PendingAction};
use crate::prettify;
use crate::find::{self, FindAction, FindState, GotoAction, GotoState};
use crate::folding::{self, Folds};
use crate::search::{self, SearchAction, SearchState};
use crate::session::{SESSION_KEY, Session};
use crate::settings::EditorSettings;
use crate::source_control::{self, DiffAction, ScmUi};
use crate::symbols::{self, PickerAction, SymbolPicker};
use crate::tab_bar;
use crate::palette::{self, Item, Palette, PaletteAction, PaletteMode};
use crate::git_log::GitLogPanel;
use crate::terminal::{self, Terminal};
use crate::theme::{self, ThemeId};
use crate::shortcuts::{self, ShortcutAction, consume_shortcut};
use crate::welcome::{self, WelcomeAction};
use crate::zoom;

/// Storage key under which eframe remembers the interface language.
const UI_LANGUAGE_KEY: &str = "ui_language";

/// Storage key under which eframe remembers the recently opened files and
/// folders.
const HISTORY_KEY: &str = "recent_paths";

/// Storage key under which eframe remembers the chosen color theme.
const THEME_KEY: &str = "theme";

/// Storage key under which eframe remembers the editor's font size.
const FONT_SIZE_KEY: &str = "font_size";

/// Storage key under which eframe remembers whether auto-save is on.
const AUTO_SAVE_KEY: &str = "auto_save";
/// eframe storage key of the editor settings (a JSON object).
const EDITOR_SETTINGS_KEY: &str = "editor_settings";
const AGENT_SETTINGS_KEY: &str = "agent_settings";
const AGENT_PANEL_OPEN_KEY: &str = "agent_panel_open";

/// Seconds between checks for open files changed by other programs.
pub(crate) const DISK_CHECK_SECS: f64 = 2.0;

/// How long the typing must pause before auto-save writes the open files.
const AUTOSAVE_SECS: f64 = 1.0;

/// The width of the seam between the two editor views, in points.
const SPLIT_GAP: f32 = 1.0;

/// Least time between two updates of the gutter's git change markers.
pub(crate) const MARKS_INTERVAL: Duration = Duration::from_millis(250);

/// Largest file the editor opens. egui lays out the whole document, on every
/// edit: past this size each keystroke takes well over a frame.
pub(crate) const MAX_OPEN_BYTES: u64 = 10 * 1024 * 1024;

/// Under the editor's id, the `char` index it was last right-clicked at.
pub(crate) const CONTEXT_CHAR: &str = "context_char";

/// Least room worth giving an Open Recent entry's folder; with less, only
/// the row's hover text shows it.
pub(crate) const MIN_RECENT_FOLDER_WIDTH: f32 = 48.0;

static NEXT_TAB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_tab_id() -> u64 {
    NEXT_TAB_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Debug, PartialEq)]
pub struct DocumentTab {
    /// Stable monotonic identity for egui widget state (undo stack, scroll,
    /// caret) so closing an earlier tab never shifts state into another tab.
    pub id: u64,
    pub text_content: String,
    pub saved_content: String,
    pub current_path: Option<PathBuf>,
    pub active_language: Language,
    pub language_override: Option<Language>,
    /// Line-by-line highlight state, so an edit only re-parses the lines it touched.
    pub highlight_cache: DocumentHighlightCache,
    /// The file as this tab last read or wrote it, to notice other programs
    /// changing it.
    pub disk_stamp: Option<DiskStamp>,
    /// The file changed on disk while this tab had unsaved edits; the user
    /// is asked which version to keep.
    pub disk_conflict: bool,
    /// Lines the user bookmarked; they follow edits.
    pub bookmarks: Bookmarks,
    /// HEAD's copy of the file, once git delivered it.
    pub git_base: Option<Base>,
    /// The lines that differ from `git_base`, for the gutter.
    pub line_marks: LineMarks,
    /// The text `line_marks` were computed for.
    pub(crate) marks_text: Option<String>,
    /// The caret, as a `char` index, and the editor's vertical scroll offset
    /// in points, as of the last frame the tab was drawn. Written to the
    /// session, so the tab reopens where it was left.
    pub caret: usize,
    pub scroll: f32,
    /// Set on a tab the session restored: its caret and scroll are put back
    /// the first time the tab is drawn, then this is cleared.
    pub restore_view: bool,
    /// The folded blocks; per tab, not saved.
    pub folds: Folds,
    /// The text `folds` and `foldable` were last checked against.
    fold_text: Option<String>,
    /// The foldable blocks of `fold_text`, as `folding::foldable` gives them.
    foldable: Vec<(usize, usize)>,
    /// The hidden `char` ranges of `fold_text`, and the folds they are for.
    hidden: Option<(Folds, Vec<(usize, usize)>)>,
}

/// Modified time and size of a file: when either moves, the file changed.
pub type DiskStamp = (SystemTime, u64);

/// The [`DiskStamp`] of the file at `path`, if it can be read.
pub(crate) fn disk_stamp(path: &Path) -> Option<DiskStamp> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// The contents of the file at `path` and its [`DiskStamp`]. A file over
/// [`MAX_OPEN_BYTES`] is refused with [`std::io::ErrorKind::FileTooLarge`]
/// before any of it is read.
pub(crate) fn read_document(path: &Path) -> Result<(String, Option<DiskStamp>), std::io::Error> {
    // Stamped before reading: a write in between shows as a change.
    let stamp = disk_stamp(path);
    if fs::metadata(path)?.len() > MAX_OPEN_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            "file too large to open",
        ));
    }
    Ok((fs::read_to_string(path)?, stamp))
}

impl Default for DocumentTab {
    fn default() -> Self {
        Self::default_new()
    }
}

impl DocumentTab {
    pub fn default_new() -> Self {
        Self {
            id: next_tab_id(),
            text_content: String::new(),
            saved_content: String::new(),
            current_path: None,
            active_language: Language::PlainText,
            language_override: None,
            highlight_cache: DocumentHighlightCache::default(),
            disk_stamp: None,
            disk_conflict: false,
            bookmarks: Bookmarks::default(),
            git_base: None,
            line_marks: LineMarks::default(),
            marks_text: None,
            caret: 0,
            scroll: 0.0,
            restore_view: false,
            folds: Folds::default(),
            fold_text: None,
            foldable: Vec::new(),
            hidden: None,
        }
    }

    pub fn from_file(path: PathBuf) -> Result<Self, std::io::Error> {
        let (content, disk_stamp) = read_document(&path)?;
        let active_language = Language::from_path(&path);
        Ok(Self {
            id: next_tab_id(),
            text_content: content.clone(),
            saved_content: content,
            current_path: Some(path),
            active_language,
            language_override: None,
            highlight_cache: DocumentHighlightCache::default(),
            disk_stamp,
            disk_conflict: false,
            bookmarks: Bookmarks::default(),
            git_base: None,
            line_marks: LineMarks::default(),
            marks_text: None,
            caret: 0,
            scroll: 0.0,
            restore_view: false,
            folds: Folds::default(),
            fold_text: None,
            foldable: Vec::new(),
            hidden: None,
        })
    }

    pub fn is_dirty(&self) -> bool {
        self.text_content != self.saved_content
    }

    /// Moves the bookmarks along with the edits made since the last call.
    pub fn sync_bookmarks(&mut self) {
        self.bookmarks.sync(&self.text_content);
    }

    /// Moves the folds along with the edits made since the last call, and
    /// finds the foldable blocks again. Folding is off, and every fold
    /// dropped, in a document too large to highlight.
    pub fn sync_folds(&mut self) {
        if self.fold_text.as_ref() == Some(&self.text_content) {
            return;
        }
        if text_content_exceeds_highlight_limit(&self.text_content) {
            self.folds.clear();
            self.foldable.clear();
            self.fold_text = None;
            self.hidden = None;
            return;
        }
        if let Some(old) = &self.fold_text {
            self.folds.follow_edit(old, &self.text_content);
        }
        self.foldable = folding::foldable(&self.text_content);
        self.fold_text = Some(self.text_content.clone());
        self.hidden = None;
    }

    /// The `char` ranges the folds hide, sorted and apart, worked out again
    /// only when the text or the folds changed.
    pub fn hidden_ranges(&mut self) -> &[(usize, usize)] {
        self.sync_folds();
        if self.hidden.as_ref().is_none_or(|(folds, _)| *folds != self.folds) {
            let ranges = folding::hidden_ranges_of(&self.text_content, &self.foldable, &self.folds);
            self.hidden = Some((self.folds.clone(), ranges));
        }
        self.hidden.as_ref().map_or(&[], |(_, ranges)| ranges)
    }

    pub fn is_pristine(&self) -> bool {
        self.current_path.is_none() && !self.is_dirty() && self.text_content.is_empty()
    }

    /// The file name, or `untitled` for a document never saved.
    pub fn file_display_name(&self, untitled: &str) -> String {
        self.current_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| untitled.to_owned())
    }

    pub fn effective_language(&self) -> Language {
        self.language_override.unwrap_or(self.active_language)
    }

    /// How this document appears in the tab strip.
    pub fn tab_view(&self, untitled: &str) -> tab_bar::TabView {
        tab_bar::TabView {
            title: self.file_display_name(untitled),
            tooltip: self.current_path.as_ref().map(|p| p.display().to_string()),
            language: self.effective_language(),
            dirty: self.is_dirty(),
        }
    }

    pub fn save(&mut self) -> Result<(), std::io::Error> {
        if let Some(ref path) = self.current_path {
            file_ops::write_atomic(path, &self.text_content)?;
            self.saved_content = self.text_content.clone();
            self.disk_stamp = disk_stamp(path);
            self.disk_conflict = false;
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No file path specified",
            ))
        }
    }
}

/// Which editor pane holds the keyboard, when the document is shown twice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Pane {
    /// The editor above the split; the only one while the split is off.
    #[default]
    Main,
    /// The second view of the same document, on the right.
    Split,
}

/// What the sidebar shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarView {
    #[default]
    Explorer,
    SourceControl,
}

/// A git command that waits for the user to confirm it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitConfirm {
    /// Throwing work-tree changes away cannot be undone.
    Discard(Vec<FileChange>),
    /// Nothing is staged: stage everything, then commit this message.
    CommitAll(String),
    /// Check a commit out, detaching HEAD.
    Checkout(String),
    /// Make a file what it was in a commit.
    RestoreFile { hash: String, path: PathBuf },
    /// Delete a local branch.
    DeleteBranch(String),
}

pub struct TextEditorApp {
    pub tabs: Vec<DocumentTab>,
    pub active_tab_index: usize,
    /// The open folder's tree; `None` until a folder is opened.
    pub explorer: Option<Explorer>,
    /// Whether the sidebar is shown.
    pub show_sidebar: bool,
    /// Which view the sidebar shows.
    pub sidebar_view: SidebarView,
    pub pending_action: Option<PendingAction>,
    pub show_about_modal: bool,
    pub about: AboutState,
    pub status_message: Option<(String, bool)>, // (message, is_error)
    /// The caret's line and column as the status bar last showed them.
    pub(crate) status_position: Option<(usize, usize)>,
    /// The bookmark count the status bar last showed.
    pub(crate) status_bookmarks: usize,
    /// Show the window listing the active document's bookmarks.
    pub show_bookmarks: bool,
    /// egui's clock when the open files were last compared with the disk.
    pub(crate) last_disk_check: f64,
    pub highlighter: SyntaxHighlighter,
    /// The editor's last layout, reused while the text does not change.
    /// Kept for the active tab only: a galley takes tens of bytes per
    /// character.
    pub(crate) editor_layout: LayoutCache,
    /// The split view's layout; separate, because the two panes have
    /// different widths to wrap at.
    pub(crate) editor_layout_split: LayoutCache,
    /// Show the document in a second view beside the editor. `View >
    /// Split Editor`.
    pub split: bool,
    /// The pane the keyboard was last in.
    pub focused_pane: Pane,
    /// Wrap long lines to the window width. Off by default: lines run on and
    /// the editor scrolls sideways instead.
    pub word_wrap: bool,
    /// Show the line-number gutter left of the text. On by default, as in
    /// VS Code.
    pub show_line_numbers: bool,
    /// Draw a thin line at each indentation level. On by default, as in VS
    /// Code.
    pub show_indent_guides: bool,
    /// Draw a dot for every space and an arrow for every tab. Off by
    /// default: it is an aid, not something to read code through.
    pub show_whitespace: bool,
    /// Save every dirty file with a path of its own once the typing pauses,
    /// and when the window loses focus. Off by default.
    pub auto_save: bool,
    /// Whether the Settings window is open.
    pub show_settings: bool,
    /// Indentation and on-save settings, edited in the Settings window.
    pub editor_settings: EditorSettings,
    /// egui's clock when auto-save fires; `None` while nothing waits.
    pub(crate) autosave_due: Option<f64>,
    /// Whether any tab was dirty last frame, to notice an edit that did not
    /// come through the editor (Find and Replace, Prettify).
    pub(crate) autosave_dirty: bool,
    /// Whether the window had the keyboard last frame, to save when it goes.
    pub(crate) was_focused: bool,
    /// Show who last changed each line, in a column left of the gutter.
    pub show_blame: bool,
    /// Distraction-free mode: fullscreen, with only the editor shown.
    pub zen_mode: bool,
    /// Show the rendered Markdown pane beside the editor. Only takes effect
    /// on a Markdown tab; the choice survives switching to another tab.
    pub show_markdown_preview: bool,
    pub markdown_preview: MarkdownPreview,
    pub scroll_sync: ScrollSync,
    /// Interface translations and the language in use.
    pub i18n: I18n,
    pub find: FindState,
    pub goto: GotoState,
    pub symbol_picker: SymbolPicker,
    pub search: SearchState,
    /// One-shot asks for the editor widget, applied on its next frame.
    pub editor_request: EditorRequest,
    /// The editor a click on the menu bar took the focus from. It gets the
    /// focus and its selection back once every menu has closed.
    pub menu_focus: Option<egui::Id>,
    /// Show the Console panel (the integrated terminal) below the editor.
    pub show_console: bool,
    /// The shells of the Console panel, one per tab. Hiding the panel keeps
    /// them running.
    pub consoles: Vec<Terminal>,
    /// The tab of `consoles` the panel shows.
    pub active_console_index: usize,
    /// The Agent panel on the right is shown.
    pub show_agent: bool,
    /// The ACP session and the panel's own state.
    pub agent: AgentPanel,
    /// Settings → Agent.
    pub agent_settings: AgentSettings,
    /// Show the Git Log panel below the editor: every git command the
    /// editor ran, with its output.
    pub show_git_log: bool,
    pub git_log: GitLogPanel,
    /// Show the Problems panel below the editor (LSP diagnostics).
    pub show_problems: bool,
    /// Minimal LSP client manager (diagnostics, definition, hover, rename, actions).
    pub lsp: crate::lsp::LspManager,
    pub(crate) pending_lsp_def: Option<(u64, u64, String, Language, usize)>,
    pub(crate) pending_lsp_hover: Option<(u64, egui::Pos2)>,
    pub(crate) pending_lsp_rename: Option<u64>,
    pub(crate) pending_lsp_actions: Option<u64>,
    pub(crate) lsp_rename: Option<LspRenameUi>,
    pub(crate) lsp_actions: Option<Vec<crate::lsp::CodeAction>>,
    pub(crate) last_hover_target: Option<(PathBuf, usize, Instant, bool)>,
    pub(crate) lsp_hover_text: Option<(egui::Pos2, String)>,
    /// In-flight background external formatter job (`Ctrl+Shift+I`).
    pub(crate) pending_format: Option<PendingFormat>,
    /// Set once exit has been confirmed (or no tabs are dirty), so the native
    /// window close handler lets the window close.
    pub(crate) allow_close: bool,
    /// The Command Palette / Quick Open popup.
    pub palette: Palette,
    /// Recently opened files and folders, for File > Open Recent.
    pub history: History,
    /// The color theme picked in View > Theme; `System` follows the OS.
    pub theme: ThemeId,
    /// The size of the editor's font, in points. One number for the editor,
    /// the gutter, the diff view and the terminal.
    pub font_size: f32,
    /// Git status of the open folder, or of the active file's folder.
    pub git: GitState,
    /// The name typed in the status bar's branch menu.
    pub new_branch_name: String,
    /// The Source Control view's commit message and open lists.
    pub scm: ScmUi,
    /// A git command asking for confirmation.
    pub git_confirm: Option<GitConfirm>,
    /// An Explorer entry waiting for the user to confirm its move to the Trash.
    pub pending_delete: Option<PathBuf>,
    /// The Git Graph in place of the editor while `Some`.
    pub git_graph: Option<GitGraphUi>,
    /// The side-by-side diff of the active document in place of the
    /// editor while `Some`.
    pub diff_view: Option<DiffViewUi>,
    /// The start page in place of the editor; back whenever no tab is left.
    pub show_welcome: bool,
    /// When the gutter's change markers were last computed.
    pub(crate) last_marks_at: Option<Instant>,
    /// The popup a click on a gutter change marker opened.
    pub hunk_popup: Option<HunkPopup>,
}

/// A gutter change marker's popup: what the lines were before, with Revert
/// and Stage.
#[derive(Clone, Debug, PartialEq)]
pub struct HunkPopup {
    /// The tab it was opened on; it closes when another tab is shown.
    pub tab: usize,
    /// The 1-based line whose marker was clicked.
    pub line: usize,
    /// Where it opens, beside the marker.
    pub pos: egui::Pos2,
}

/// State of the LSP Rename Symbol (`F2`) dialog.
#[derive(Clone, Debug)]
pub struct LspRenameUi {
    pub path: PathBuf,
    pub language: Language,
    pub line: u32,
    pub col: u32,
    pub original: String,
    pub input: String,
    pub focus: bool,
}

/// An external Prettify subprocess running on a background thread.
pub(crate) struct PendingFormat {
    pub tab_id: u64,
    pub original_len: usize,
    pub original_hash: u64,
    pub rx: std::sync::mpsc::Receiver<Result<String, String>>,
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// What the app wants done to the editor widget, which only `render_editor`
/// can reach.
#[derive(Clone, Default)]
pub struct EditorRequest {
    /// Give the editor keyboard focus.
    pub focus: bool,
    /// Press `Ctrl+<key>` in the editor (undo and redo).
    pub key: Option<egui::Key>,
    /// Put the caret at this `char` index and scroll to it.
    pub goto: Option<usize>,
    /// Select this `char` range before the editor handles this frame's
    /// input (restores the selection a menu took).
    pub select: Option<find::Range>,
    /// Paint this `char` range as selected while egui shows no selection of
    /// its own (the editor has lost focus to a menu). Set every frame.
    pub inactive_selection: Option<find::Range>,
    /// Scroll this `char` range into view.
    pub reveal: Option<find::Range>,
    /// Paint this `char` range as the current find match. Set every frame.
    pub highlight: Option<find::Range>,
    /// Auto-indent on Enter and auto-close brackets and quotes, by the rules
    /// of this language. `None` leaves typing to `TextEdit`.
    pub auto_edit: Option<Language>,
    /// Indentation settings for auto-indent and Tab / Shift+Tab.
    pub editor_settings: EditorSettings,
    /// Box the bracket at the caret and its partner.
    pub match_brackets: bool,
    /// The `char` ranges folded away (sorted, apart), laid out at zero
    /// height. Set every frame.
    pub hidden: Vec<(usize, usize)>,
    /// Line ranges `(header, last)` of the foldable blocks, for the
    /// gutter's chevrons. Empty while folding is off. Set every frame.
    pub foldable: Vec<(usize, usize)>,
    /// LSP diagnostics for the active document.
    pub diagnostics: std::sync::Arc<[crate::lsp::Diagnostic]>,
}

impl Default for TextEditorApp {
    fn default() -> Self {
        Self {
            tabs: vec![DocumentTab::default_new()],
            active_tab_index: 0,
            explorer: None,
            show_sidebar: false,
            sidebar_view: SidebarView::Explorer,
            pending_action: None,
            show_about_modal: false,
            about: AboutState::default(),
            status_message: None,
            status_position: None,
            status_bookmarks: 0,
            show_bookmarks: false,
            last_disk_check: 0.0,
            highlighter: SyntaxHighlighter::new(),
            editor_layout: LayoutCache::default(),
            editor_layout_split: LayoutCache::default(),
            split: false,
            focused_pane: Pane::Main,
            word_wrap: false,
            show_line_numbers: true,
            show_indent_guides: true,
            show_whitespace: false,
            auto_save: false,
            show_settings: false,
            editor_settings: EditorSettings::default(),
            autosave_due: None,
            autosave_dirty: false,
            was_focused: true,
            show_blame: false,
            zen_mode: false,
            show_markdown_preview: false,
            markdown_preview: MarkdownPreview::default(),
            scroll_sync: ScrollSync::default(),
            i18n: I18n::builtin(),
            find: FindState::default(),
            goto: GotoState::default(),
            symbol_picker: SymbolPicker::default(),
            search: SearchState::default(),
            editor_request: EditorRequest::default(),
            menu_focus: None,
            show_console: false,
            consoles: Vec::new(),
            active_console_index: 0,
            show_agent: false,
            agent: AgentPanel::default(),
            agent_settings: AgentSettings::default(),
            show_git_log: false,
            git_log: GitLogPanel::default(),
            show_problems: false,
            lsp: crate::lsp::LspManager::default(),
            pending_lsp_def: None,
            pending_lsp_hover: None,
            pending_lsp_rename: None,
            pending_lsp_actions: None,
            lsp_rename: None,
            lsp_actions: None,
            last_hover_target: None,
            lsp_hover_text: None,
            pending_format: None,
            allow_close: false,
            palette: Palette::default(),
            history: History::default(),
            theme: ThemeId::System,
            font_size: zoom::DEFAULT_SIZE,
            git: GitState::default(),
            new_branch_name: String::new(),
            scm: ScmUi::default(),
            git_confirm: None,
            pending_delete: None,
            git_graph: None,
            diff_view: None,
            show_welcome: true,
            last_marks_at: None,
            hunk_popup: None,
        }
    }
}

/// egui's bundled fonts have no CJK glyphs; borrow one from the system so
/// Chinese text renders instead of boxes. Silently skipped when none is found.
fn install_cjk_fallback_font(ctx: &egui::Context) {
    const CANDIDATES: [&str; 6] = [
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
    ];
    let Some(bytes) = CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("cjk".to_owned(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}

impl TextEditorApp {
    /// The app as eframe starts it: language files from disk, and the saved
    /// or the system interface language.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_cjk_fallback_font(&cc.egui_ctx);
        // egui zooms the whole window on `Ctrl++` and `Ctrl+-` by itself.
        // The editor has its own font size, which those keys drive instead,
        // so egui's zoom is turned off.
        cc.egui_ctx.options_mut(|options| options.zoom_with_keyboard = false);
        let (mut i18n, errors) = I18n::load(&i18n::search_dirs());
        let saved = cc
            .storage
            .and_then(|storage| storage.get_string(UI_LANGUAGE_KEY));
        i18n.choose_initial(saved.as_deref(), i18n::system_language().as_deref());
        let status_message = errors.first().map(|e| {
            let message = i18n.tf(
                "msg.language_load_failed",
                &[("file", &e.file), ("error", &e.error)],
            );
            (message, true)
        });
        let mut app = Self {
            i18n,
            status_message,
            history: saved_history(cc.storage),
            theme: saved_theme(cc.storage),
            font_size: saved_font_size(cc.storage),
            auto_save: saved_auto_save(cc.storage),
            show_settings: false,
            editor_settings: saved_editor_settings(cc.storage),
            // A panel restored open waits for Restart: no agent starts with
            // the app.
            show_agent: cc
                .storage
                .and_then(|storage| storage.get_string(AGENT_PANEL_OPEN_KEY))
                .is_some_and(|text| text == "true"),
            agent_settings: AgentSettings::from_storage(
                cc.storage.and_then(|storage| storage.get_string(AGENT_SETTINGS_KEY)).as_deref(),
            ),
            ..Default::default()
        };
        saved_session(cc.storage).restore(&mut app);
        app
    }

    pub fn active_tab(&self) -> &DocumentTab {
        &self.tabs[self.active_tab_index]
    }

    pub fn active_tab_mut(&mut self) -> &mut DocumentTab {
        &mut self.tabs[self.active_tab_index]
    }

    pub fn is_dirty(&self) -> bool {
        self.active_tab().is_dirty()
    }

    pub fn any_dirty(&self) -> bool {
        self.tabs.iter().any(|t| t.is_dirty())
    }

    pub fn file_display_name(&self) -> String {
        self.active_tab()
            .file_display_name(self.i18n.t("doc.untitled"))
    }

    /// Name of `lang` in the menus: translated for plain text, the
    /// language's own name otherwise.
    pub fn language_label(&self, lang: Language) -> String {
        match lang {
            Language::PlainText => self.i18n.t("language.plain_text").to_owned(),
            other => other.display_name().to_owned(),
        }
    }

    pub fn window_title(&self) -> String {
        if self.show_welcome {
            return "Red Text Editor".to_owned();
        }
        let dirty_flag = if self.is_dirty() { " *" } else { "" };
        format!("{}{dirty_flag} - Red Text Editor", self.file_display_name())
    }

    /// The language actually used for highlighting: the manual override if set,
    /// otherwise the language auto-detected from the current file.
    pub fn effective_language(&self) -> Language {
        self.active_tab().effective_language()
    }

    /// Adds or removes the bookmark on `line` of the active document.
    pub fn toggle_bookmark(&mut self, line: usize) {
        let tab = self.active_tab_mut();
        tab.bookmarks.toggle(line, &tab.text_content);
    }

    /// The list of the active document's bookmarks, while it is open;
    /// picking one moves the caret there.
    fn show_bookmarks_window(&mut self, ctx: &egui::Context) {
        if !self.show_bookmarks || self.zen_mode {
            return;
        }
        let rows = self.bookmarked_rows();
        let caret_line = self.caret_position(ctx).map(|(line, _)| line);
        let mut open = true;
        let picked = modals::show_bookmarks_panel(ctx, &mut open, &rows, caret_line, &self.i18n);
        self.show_bookmarks = open;
        if let Some(line) = picked {
            self.goto_line(line);
        }
    }

    /// The active document's bookmarked lines, with their text.
    fn bookmarked_rows(&self) -> Vec<(usize, &str)> {
        let tab = self.active_tab();
        let mut texts = tab.text_content.split('\n').zip(1..);
        tab.bookmarks
            .lines()
            .filter_map(|line| {
                texts
                    .find(|&(_, n)| n == line)
                    .map(|(text, _)| (line, text))
            })
            .collect()
    }

    /// Working directory for external formatters on `tab_index` (the file's
    /// folder, else the open workspace root), so project configs are found.
    fn format_cwd(&self, tab_index: usize) -> Option<PathBuf> {
        self.tabs
            .get(tab_index)
            .and_then(|t| t.current_path.as_deref())
            .and_then(Path::parent)
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .or_else(|| self.explorer.as_ref().map(|e| e.root().to_path_buf()))
    }

    /// Re-indents the active document in place, reporting the outcome in the
    /// status bar.
    pub fn prettify_document(&mut self) {
        let language = self.effective_language();
        let cwd = self.format_cwd(self.active_tab_index);
        let message = if !prettify::supports(language) {
            (self.i18n.t("msg.prettify_unsupported").to_owned(), true)
        } else {
            match prettify::prettify_in(language, &self.active_tab().text_content, cwd.as_deref()) {
                Ok(text) => {
                    if text != self.active_tab().text_content {
                        self.active_tab_mut().text_content = text;
                    }
                    (self.i18n.t("msg.prettified").to_owned(), false)
                }
                Err(error) => (self.i18n.tf("msg.prettify_failed", &[("error", &error)]), true),
            }
        };
        self.status_message = Some(message);
    }

    /// Interactive Prettify: formats JSON/HTML/CSS inline immediately and runs
    /// external formatters (`rustfmt`, `prettier`, `gofmt`, ...) on a
    /// background thread so the UI never freezes.
    pub fn prettify_document_async(&mut self, ctx: &egui::Context) {
        let language = self.effective_language();
        if !prettify::supports(language) || prettify::is_in_process(language) {
            let before_len = self.active_tab().text_content.len();
            let before_hash = text_hash(&self.active_tab().text_content);
            self.prettify_document();
            let after = &self.active_tab().text_content;
            if after.len() != before_len || text_hash(after) != before_hash {
                self.note_edit(ctx);
            }
            return;
        }
        let tab = self.active_tab();
        let tab_id = tab.id;
        let text = tab.text_content.clone();
        let original_len = text.len();
        let original_hash = text_hash(&text);
        let cwd = self.format_cwd(self.active_tab_index);
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let result = prettify::prettify_in(language, &text, cwd.as_deref());
            let _ = tx.send(result);
            repaint.request_repaint();
        });
        self.pending_format = Some(PendingFormat {
            tab_id,
            original_len,
            original_hash,
            rx,
        });
        self.status_message = Some((self.i18n.t("msg.formatting").to_owned(), false));
    }

    /// Polls any in-flight background Prettify job and applies it if the tab
    /// has not been edited since formatting started.
    fn poll_prettify(&mut self, ctx: &egui::Context) {
        let result = match self.pending_format.as_ref() {
            Some(pending) => match pending.rx.try_recv() {
                Ok(res) => Some(Ok(res)),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
            },
            None => None,
        };
        let Some(outcome) = result else { return };
        let Some(pending) = self.pending_format.take() else {
            return;
        };
        let Ok(res) = outcome else { return };
        match res {
            Ok(formatted) => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == pending.tab_id)
                    && tab.text_content.len() == pending.original_len
                    && text_hash(&tab.text_content) == pending.original_hash
                {
                    if formatted != tab.text_content {
                        tab.text_content = formatted;
                        tab.caret = tab.caret.min(tab.text_content.chars().count());
                        self.note_edit(ctx);
                    }
                    self.status_message = Some((self.i18n.t("msg.prettified").to_owned(), false));
                }
            }
            Err(error) => {
                self.status_message =
                    Some((self.i18n.tf("msg.prettify_failed", &[("error", &error)]), true));
            }
        }
    }

    pub(crate) fn send_editor_key(&mut self, key: egui::Key) {
        self.editor_request.focus = true;
        self.editor_request.key = Some(key);
    }

    /// Rewrites the active document around its selection and hands the
    /// editor the selection to show next frame. A caret the editor has not
    /// placed yet counts as the start of the document.
    fn edit_lines(
        &mut self,
        ctx: &egui::Context,
        edit: impl FnOnce(&str, line_ops::Range) -> Option<line_ops::Edit>,
    ) {
        let selection = self.editor_selection(ctx).unwrap_or((0, 0));
        let Some(edit) = edit(&self.active_tab().text_content, selection) else {
            return;
        };
        self.active_tab_mut().text_content = edit.text;
        self.editor_request.focus = true;
        self.editor_request.select = Some(edit.selection);
        self.editor_request.reveal = Some(edit.selection);
    }

    /// Edit > Toggle Line Comment, in the active document's language.
    pub fn toggle_comment(&mut self, ctx: &egui::Context) {
        match line_ops::comment_style(self.effective_language()) {
            Some(style) => {
                self.edit_lines(ctx, |text, sel| line_ops::toggle_comment(text, sel, style));
            }
            None => {
                self.status_message =
                    Some((self.i18n.t("msg.comment_unsupported").to_owned(), true));
            }
        }
    }

    /// Edit > Select Next Match: the word at the caret, then each further
    /// occurrence of the selection.
    pub fn select_next_match(&mut self, ctx: &egui::Context) {
        let selection = self.editor_selection(ctx).unwrap_or((0, 0));
        if let Some(range) = line_ops::select_next_match(&self.active_tab().text_content, selection)
        {
            self.editor_request.focus = true;
            self.editor_request.select = Some(range);
            self.editor_request.reveal = Some(range);
        }
    }

    /// Edit > Go to Bracket: the caret jumps by the partner of the bracket
    /// it touches. A selection counts from its start, as in VS Code.
    pub fn go_to_bracket(&mut self, ctx: &egui::Context) {
        let (start, _) = self.editor_selection(ctx).unwrap_or((0, 0));
        if let Some(at) = brackets::jump_target(&self.active_tab().text_content, start) {
            self.editor_request.focus = true;
            self.editor_request.select = Some((at, at));
            self.editor_request.reveal = Some((at, at));
        }
    }

    /// Fold: folds the innermost unfolded block holding the caret's line,
    /// its header included. Unfold (`fold` false): unfolds the innermost
    /// folded one. As VS Code's Fold and Unfold.
    pub fn fold_at_caret(&mut self, ctx: &egui::Context, fold: bool) {
        let (caret, _) = self.editor_selection(ctx).unwrap_or((0, 0));
        let tab = self.active_tab_mut();
        tab.sync_folds();
        let line = find::line_col(&tab.text_content, caret).0 - 1;
        let header = folding::enclosing(&tab.foldable, line)
            .into_iter()
            .find(|&header| tab.folds.is_folded(header) != fold);
        match header {
            Some(header) if fold => tab.folds.fold(header),
            Some(header) => tab.folds.unfold(header),
            None => return,
        }
        self.keep_caret_visible(ctx);
    }

    /// A caret that a fold just hid moves to the end of the fold's header,
    /// as in VS Code; left there, the editor would unfold it again.
    fn keep_caret_visible(&mut self, ctx: &egui::Context) {
        let (caret, _) = self.editor_selection(ctx).unwrap_or((0, 0));
        let hidden = self.active_tab_mut().hidden_ranges();
        let at = hidden.partition_point(|&(_, end)| end < caret);
        if let Some(&(start, _)) = hidden.get(at).filter(|&&(start, _)| start < caret) {
            self.editor_request.focus = true;
            self.editor_request.select = Some((start, start));
        }
    }

    fn saved_selection_id(&self) -> egui::Id {
        self.editor_id().with("saved_selection")
    }

    /// The id of the editor the app acts on: the pane with the keyboard,
    /// the only one while the split is off.
    pub(crate) fn editor_id(&self) -> egui::Id {
        let pane = if self.split { self.focused_pane } else { Pane::Main };
        self.editor_id_of(pane)
    }

    /// The widget id of one editor pane, for the active tab.
    pub(crate) fn editor_id_of(&self, pane: Pane) -> egui::Id {
        let tab_id = self.tabs[self.active_tab_index].id;
        match pane {
            Pane::Main => egui::Id::unique(("editor", tab_id)),
            Pane::Split => egui::Id::unique(("editor-split", tab_id)),
        }
    }

    /// The non-empty selection the editor had on its last focused frame.
    fn saved_selection(&self, ctx: &egui::Context) -> Option<find::Range> {
        ctx.data(|d| d.get_temp::<find::Range>(self.saved_selection_id()))
    }

    /// The editor's selection as sorted `char` indices, or just the caret.
    pub(crate) fn editor_selection(&self, ctx: &egui::Context) -> Option<find::Range> {
        // The start page hides the editor; its old selection means nothing.
        if self.show_welcome {
            return None;
        }
        // egui collapses the selection once the editor loses focus, so while
        // a menu holds that focus use the one remembered from before.
        if self.menu_focus == Some(self.editor_id())
            && let Some(range) = self.saved_selection(ctx)
        {
            return Some(range);
        }
        let state = egui::TextEdit::load_state(ctx, self.editor_id())?;
        let range = state.cursor.char_range()?;
        let (a, b) = (range.primary.index.0, range.secondary.index.0);
        Some((a.min(b), a.max(b)))
    }

    /// The selected text, if any. Read by the app, not the editor: the menu
    /// holds the focus, so the editor cannot answer a copy itself.
    fn selected_text(&self, ctx: &egui::Context) -> Option<(find::Range, String)> {
        let (a, b) = self.editor_selection(ctx).filter(|(a, b)| a < b)?;
        let text = self.active_tab().text_content.chars().skip(a).take(b - a).collect();
        Some(((a, b), text))
    }

    /// Edit > Copy: puts the selection on the clipboard. The selection stays;
    /// see [`Self::return_focus_after_menu`].
    pub(crate) fn copy_selection(&mut self, ctx: &egui::Context) {
        if let Some((_, text)) = self.selected_text(ctx) {
            ctx.copy_text(text);
        }
        self.editor_request.focus = true;
    }

    /// Edit > Cut: copies the selection, then deletes it.
    pub(crate) fn cut_selection(&mut self, ctx: &egui::Context) {
        if let Some(((a, b), text)) = self.selected_text(ctx) {
            ctx.copy_text(text);
            let content = &mut self.active_tab_mut().text_content;
            let start = content.char_indices().nth(a).map_or(content.len(), |(i, _)| i);
            let end = content.char_indices().nth(b).map_or(content.len(), |(i, _)| i);
            content.replace_range(start..end, "");
            self.editor_request.goto = Some(a);
            ctx.data_mut(|d| d.remove::<find::Range>(self.saved_selection_id()));
        }
        self.editor_request.focus = true;
    }

    /// Edit > Paste: the editor pastes at the caret, over the selection once
    /// it is restored (see [`Self::return_focus_after_menu`]).
    pub(crate) fn paste_clipboard(&mut self, ctx: &egui::Context) {
        self.editor_request.focus = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
    }

    /// Notes that a click on the menu bar (`menu_bar`) took the focus from
    /// the editor, which had it when the frame began.
    fn note_menu_click(&mut self, ctx: &egui::Context, editor_had_focus: bool, menu_bar: egui::Rect) {
        let clicked_menu_bar = ctx.input(|i| {
            i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| menu_bar.contains(p))
        });
        if editor_had_focus && clicked_menu_bar {
            self.menu_focus = Some(self.editor_id());
        }
    }

    /// Once every menu has closed, gives the editor back the focus and the
    /// selection a menu click took, unless something else took the focus
    /// (the find bar, a dialog) or another tab is now active.
    fn return_focus_after_menu(&mut self, ctx: &egui::Context) {
        let Some(id) = self.menu_focus else {
            return;
        };
        if egui::Popup::is_any_open(ctx) {
            return;
        }
        self.menu_focus = None;
        let dialog_open =
            self.show_about_modal || self.pending_action.is_some() || self.git_confirm.is_some() || self.pending_delete.is_some();
        let focus_free = ctx.memory(|m| m.focused().is_none());
        if id == self.editor_id() && !dialog_open && focus_free {
            self.editor_request.focus = true;
            self.editor_request.select = self.saved_selection(ctx);
        }
    }

    /// Opens the find bar, seeded with a one-line selection, if any.
    pub fn open_find(&mut self, ctx: &egui::Context, replace: bool) {
        self.find.visible = true;
        self.find.replace_mode = replace || (self.find.replace_mode && self.find.visible);
        self.find.focus_query = true;
        if let Some((a, b)) = self.editor_selection(ctx).filter(|(a, b)| a < b) {
            let picked: String = self.active_tab().text_content.chars().skip(a).take(b - a).collect();
            if !picked.contains('\n') {
                self.find.query = picked;
                self.find.current = None;
            }
        }
    }

    /// Opens the Find in Files panel, seeded with a one-line selection.
    pub fn open_search(&mut self, ctx: &egui::Context) {
        self.search.visible = true;
        self.search.focus_query = true;
        if let Some((a, b)) = self.editor_selection(ctx).filter(|(a, b)| a < b) {
            let picked: String = self.active_tab().text_content.chars().skip(a).take(b - a).collect();
            if !picked.contains('\n') {
                self.search.query = picked;
            }
        }
    }

    pub fn close_search(&mut self) {
        self.search.visible = false;
        self.search.clear();
        self.editor_request.focus = true;
    }

    fn open_search_hit(&mut self, path: PathBuf, line: usize) {
        self.open_file_in_tab(path);
        self.goto_line(line);
    }

    /// Enters or leaves zen mode: only the editor is shown, fullscreen.
    /// Whether the active tab is Markdown, by file extension or by the
    /// language picked from the menu, so the preview also works on an
    /// untitled tab.
    pub fn preview_available(&self) -> bool {
        self.effective_language() == Language::Markdown
    }

    /// Shows or hides the Markdown preview. Does nothing on other files.
    /// View > Split Editor: shows the document in a second view beside the
    /// editor, or closes that view. The two views share the text and scroll
    /// on their own.
    pub fn toggle_split(&mut self) {
        self.split = !self.split;
        self.focused_pane = Pane::Main;
        self.editor_request.focus = true;
    }

    pub fn toggle_markdown_preview(&mut self) {
        if self.preview_available() {
            self.show_markdown_preview = !self.show_markdown_preview;
        }
    }

    /// Whether the Markdown preview is shown; a git diff takes its place.
    pub(crate) fn previewing(&self) -> bool {
        self.show_markdown_preview
            && self.preview_available()
            && !self.zen_mode
            && self.git.diff().is_none()
            && self.git_graph.is_none()
            && self.diff_view.is_none()
            && !self.show_welcome
    }

    /// Moves the preview, and the editor with it, to the next or previous
    /// heading. Does nothing while no preview is shown.
    fn step_heading(&mut self, forward: bool) {
        if self.previewing() {
            self.markdown_preview.step(forward);
        }
    }

    pub fn toggle_zen_mode(&mut self, ctx: &egui::Context) {
        self.zen_mode = !self.zen_mode;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.zen_mode));
        self.editor_request.focus = true;
    }

    /// Writes the font size into egui's monospace text style, so the editor,
    /// the gutter, the diff view and the terminal all use it.
    ///
    /// Both styles are written, so the size survives a switch between the
    /// light and the dark theme. The style is only written when the size
    /// changed: writing it every frame would rebuild egui's font atlas for
    /// nothing.
    fn apply_font_size(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let size = zoom::clamp(self.font_size);
        if ctx.data(|d| d.get_temp::<f32>(font_size_id())) == Some(size) {
            return;
        }
        self.font_size = size;
        ctx.data_mut(|d| d.insert_temp(font_size_id(), size));
        ctx.all_styles_mut(|style| zoom::apply_to_style(style, size));
        // The window was built before the style changed, and keeps the style
        // it was made with. Give it the new size too, so the change shows
        // in this frame and not in the next one.
        zoom::apply_to_style(ui.style_mut(), size);
    }

    /// Makes the editor's font bigger or smaller.
    ///
    /// `steps` is how many steps to move: positive makes the font bigger.
    pub fn zoom(&mut self, steps: i32) {
        self.font_size = zoom::by(self.font_size, steps);
    }

    /// Returns the editor's font to its default size.
    pub fn reset_zoom(&mut self) {
        self.font_size = zoom::reset();
    }

    /// Zooms with the mouse wheel: `Ctrl` + scroll makes the text bigger or
    /// smaller, as in a browser.
    ///
    /// The scroll is taken out of the input, so the same gesture never
    /// scrolls the editor as well. egui leaves the scroll alone while the
    /// command key is down, so nothing else would have used it.
    fn zoom_with_wheel(&mut self, ctx: &egui::Context) {
        let points = ctx.input_mut(|i| {
            let mut points = 0.0;
            i.events.retain(|event| {
                let egui::Event::MouseWheel { unit, delta, modifiers, .. } = event else {
                    return true;
                };
                // Only the wheel with the command key down zooms.
                if !modifiers.command {
                    return true;
                }
                // A positive delta moves the content down, which is the
                // wheel rolling away from the user: that zooms in.
                points += zoom::wheel_points(*unit, delta.y);
                false
            });
            points
        });
        if points == 0.0 {
            return;
        }
        self.font_size = zoom::scrolled(self.font_size, points);
    }

    /// Edit > Go to Symbol: the bar listing what the active document
    /// defines. Does nothing for languages code navigation does not know.
    pub fn open_symbol_picker(&mut self) {
        let language = self.effective_language();
        if symbols::supports(language) {
            self.goto.visible = false;
            let found = symbols::symbols(&self.active_tab().text_content, language);
            self.symbol_picker.open(found);
        }
    }

    /// Opens the Command Palette in `mode`, or closes it when already open
    /// in that mode. Takes over from the other bars that read the keys.
    pub fn open_palette(&mut self, mode: PaletteMode) {
        self.palette.open(mode);
        if self.palette.visible {
            self.symbol_picker.visible = false;
            self.goto.visible = false;
        } else {
            self.editor_request.focus = true;
        }
    }

    /// Draws the palette when open, with this frame's commands or files,
    /// and acts on what the user picked.
    fn show_palette(&mut self, ctx: &egui::Context) {
        if !self.palette.visible {
            return;
        }
        let action = match self.palette.mode {
            PaletteMode::Commands => {
                let editor_hidden = self.git_graph.is_some() || self.diff_view.is_some() || self.show_welcome;
                let items: Vec<Item<ShortcutAction>> = palette::COMMANDS
                    .iter()
                    .filter(|c| !(editor_hidden && c.action.needs_editor()))
                    .map(|c| {
                        let label = match c.action {
                            ShortcutAction::SelectTheme(id) => {
                                let name = id.name().unwrap_or_else(|| self.i18n.t("theme.system"));
                                self.i18n.tf(c.key, &[("name", name)])
                            }
                            _ => self.i18n.t(c.key).to_owned(),
                        };
                        let detail = c
                            .action
                            .shortcut()
                            .map(|s| shortcuts::label(ctx, &s))
                            .unwrap_or_default();
                        Item { search: label.clone(), label, detail, payload: c.action }
                    })
                    .collect();
                palette::show(ctx, &mut self.palette, &items, None, &self.i18n, |a| {
                    PaletteAction::Run(*a)
                })
            }
            PaletteMode::Files => {
                let no_folder = self.i18n.t("palette.no_folder");
                let indexing = self.i18n.t("palette.indexing");
                let (items, status): (Vec<Item<PathBuf>>, Option<&str>) = match self.explorer.as_mut() {
                    None => (Vec::new(), Some(no_folder)),
                    Some(explorer) => {
                        let root = explorer.root().to_path_buf();
                        let (files, done) = explorer.indexed_files(ctx);
                        let items = files
                            .iter()
                            .map(|f| {
                                let relative = f.path.strip_prefix(&root).unwrap_or(&f.path);
                                let folder = relative
                                    .parent()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default();
                                Item {
                                    label: f.name.clone(),
                                    detail: folder,
                                    search: relative.display().to_string(),
                                    payload: f.path.clone(),
                                }
                            })
                            .collect();
                        (items, (!done).then_some(indexing))
                    }
                };
                palette::show(ctx, &mut self.palette, &items, status, &self.i18n, |p| {
                    PaletteAction::Open(p.clone())
                })
            }
        };
        match action {
            Some(PaletteAction::Run(action)) => {
                self.palette.close();
                // Commands that open a bar, a dialog or a panel take the
                // keyboard themselves; the rest hand it back to the editor.
                if !action.takes_keyboard() {
                    self.editor_request.focus = true;
                }
                self.apply_shortcut(ctx, action);
            }
            Some(PaletteAction::Open(path)) => {
                self.palette.close();
                self.open_file_in_tab(path);
                self.editor_request.focus = true;
            }
            Some(PaletteAction::Close) => {
                self.palette.close();
                self.editor_request.focus = true;
            }
            None => {}
        }
    }

    /// The identifier at the `char` index `at`, else at the caret, when code
    /// navigation knows the active document's language.
    fn navigation_word(&self, ctx: &egui::Context, at: Option<usize>) -> Option<(String, usize)> {
        if !symbols::navigates(self.effective_language()) {
            return None;
        }
        let at = at.or_else(|| self.editor_selection(ctx).map(|(a, _)| a))?;
        let word = symbols::word_at(&self.active_tab().text_content, at)?;
        Some((word, at))
    }

    /// Jumps to the definition of the identifier at `at` (else the caret's):
    /// in the document when it has one elsewhere, else in the open folder's
    /// files of the same language, listed when there are several.
    pub fn goto_definition(&mut self, ctx: &egui::Context, at: Option<usize>) {
        let Some((name, at)) = self.navigation_word(ctx, at) else { return };
        let language = self.effective_language();
        if let (Some(path), Some(root)) = (
            self.active_tab().current_path.clone(),
            self.lsp_root(),
        ) {
            let (line, col) = crate::lsp::char_to_pos(&self.active_tab().text_content, at);
            let tab_id = self.active_tab().id;
            let waker = Self::lsp_waker(ctx);
            if let Some(id) = self.lsp.request_definition(&path, language, &root, line, col, &waker) {
                self.pending_lsp_def = Some((id, tab_id, name, language, at));
                return;
            }
        }
        self.goto_definition_local_or_search(ctx, name, language, at);
    }

    fn goto_definition_local_or_search(
        &mut self,
        ctx: &egui::Context,
        name: String,
        language: Language,
        at: usize,
    ) {
        let text = &self.active_tab().text_content;
        let here = find::line_col(text, at).0;
        let local = symbols::symbols(text, language)
            .into_iter()
            .find(|symbol| symbol.defines(&name) && symbol.line != here);
        if let Some(symbol) = local {
            self.goto_line(symbol.line);
            return;
        }
        match self.explorer.as_ref().map(|e| e.root().to_path_buf()) {
            Some(root) => {
                self.search.visible = true;
                self.search.start_definitions(ctx, root, name, language);
            }
            None => {
                let message = self.i18n.tf("symbol.no_definition", &[("name", &name)]);
                self.status_message = Some((message, true));
            }
        }
    }

    fn lsp_root(&self) -> Option<PathBuf> {
        self.explorer
            .as_ref()
            .map(|e| e.root().to_path_buf())
            .or_else(|| {
                self.active_tab()
                    .current_path
                    .as_deref()
                    .and_then(Path::parent)
                    .filter(|p| p.is_dir())
                    .map(Path::to_path_buf)
            })
    }

    fn lsp_waker(ctx: &egui::Context) -> crate::lsp::Waker {
        let repaint = ctx.clone();
        std::sync::Arc::new(move || repaint.request_repaint())
    }

    fn poll_lsp(&mut self, ctx: &egui::Context) {
        if !self.show_welcome
            && let (Some(path), Some(root)) =
                (self.active_tab().current_path.clone(), self.lsp_root())
        {
            let lang = self.tabs[self.active_tab_index].effective_language();
            let text = &self.tabs[self.active_tab_index].text_content;
            let waker = Self::lsp_waker(ctx);
            self.lsp.sync_document(&path, lang, &root, text, &waker);
        }
        for event in self.lsp.poll() {
            match event {
                crate::lsp::LspEvent::DiagnosticsUpdated => {}
                crate::lsp::LspEvent::Definition { id, locations } => {
                    if self.pending_lsp_def.as_ref().is_some_and(|(pid, ..)| *pid == id)
                        && let Some((_, tab_id, name, language, at)) = self.pending_lsp_def.take()
                    {
                        if let Some(loc) = locations.into_iter().next() {
                            self.open_lsp_location(loc.path, loc.line, loc.col);
                        } else if self.active_tab().id == tab_id {
                            self.goto_definition_local_or_search(ctx, name, language, at);
                        }
                    }
                }
                crate::lsp::LspEvent::Hover { id, text } => {
                    if let Some((pending_id, pos)) = self.pending_lsp_hover
                        && pending_id == id
                    {
                        self.pending_lsp_hover = None;
                        self.lsp_hover_text = text.map(|t| (pos, t));
                    }
                }
                crate::lsp::LspEvent::Rename { id, edit } => {
                    if self.pending_lsp_rename == Some(id) {
                        self.pending_lsp_rename = None;
                        if edit.is_empty() {
                            self.status_message =
                                Some((self.i18n.t("lsp.no_actions").to_owned(), true));
                        } else {
                            self.apply_workspace_edit(ctx, edit);
                        }
                    }
                }
                crate::lsp::LspEvent::CodeActions { id, actions } => {
                    if self.pending_lsp_actions == Some(id) {
                        self.pending_lsp_actions = None;
                        if actions.is_empty() {
                            self.status_message =
                                Some((self.i18n.t("lsp.no_actions").to_owned(), false));
                        } else {
                            self.lsp_actions = Some(actions);
                        }
                    }
                }
            }
        }
        if self.lsp.has_pending_changes() {
            ctx.request_repaint_after(std::time::Duration::from_millis(220));
        }
    }

    /// Opens the Rename Symbol (`F2`) dialog for the identifier under the caret.
    pub fn open_rename_symbol(&mut self, ctx: &egui::Context, at: Option<usize>) {
        let Some((word, char_idx)) = self.navigation_word(ctx, at) else {
            return;
        };
        let language = self.effective_language();
        let Some(path) = self.active_tab().current_path.clone() else {
            self.status_message = Some((self.i18n.t("lsp.no_server").to_owned(), true));
            return;
        };
        if !crate::lsp::supports(language) || self.lsp_root().is_none() {
            self.status_message = Some((self.i18n.t("lsp.no_server").to_owned(), true));
            return;
        }
        let (line, col) = crate::lsp::char_to_pos(&self.active_tab().text_content, char_idx);
        self.lsp_rename = Some(LspRenameUi {
            path,
            language,
            line,
            col,
            original: word.clone(),
            input: word,
            focus: true,
        });
    }

    /// Requests LSP code actions / quick fixes (`Ctrl+.`) at the caret.
    pub fn trigger_code_actions(&mut self, ctx: &egui::Context, at: Option<usize>) {
        let language = self.effective_language();
        let Some(path) = self.active_tab().current_path.clone() else {
            self.status_message = Some((self.i18n.t("lsp.no_server").to_owned(), true));
            return;
        };
        let Some(root) = self.lsp_root() else {
            self.status_message = Some((self.i18n.t("lsp.no_server").to_owned(), true));
            return;
        };
        let char_idx = at
            .or_else(|| self.editor_selection(ctx).map(|(a, _)| a))
            .unwrap_or(self.active_tab().caret);
        let (line, col) = crate::lsp::char_to_pos(&self.active_tab().text_content, char_idx);
        let waker = Self::lsp_waker(ctx);
        if let Some(id) = self
            .lsp
            .request_code_actions(&path, language, &root, line, col, &waker)
        {
            self.pending_lsp_actions = Some(id);
        } else {
            self.status_message = Some((self.i18n.t("lsp.no_server").to_owned(), true));
        }
    }

    /// Applies an LSP `WorkspaceEdit` to open tabs (opening closed files as
    /// dirty tabs so every edit can be reviewed or saved by the user).
    pub(crate) fn apply_workspace_edit(
        &mut self,
        ctx: &egui::Context,
        edit: crate::lsp::WorkspaceEdit,
    ) {
        let mut touched = 0usize;
        for (path, edits) in edit {
            if edits.is_empty() {
                continue;
            }
            let target_canon = path.canonicalize().ok();
            let existing = self.tabs.iter().position(|t| {
                t.current_path.as_deref().is_some_and(|p| {
                    p == path.as_path()
                        || (target_canon.is_some() && p.canonicalize().ok() == target_canon)
                })
            });
            if let Some(idx) = existing {
                let updated = crate::lsp::apply_text_edits(&self.tabs[idx].text_content, &edits);
                if updated != self.tabs[idx].text_content {
                    self.tabs[idx].text_content = updated;
                    self.tabs[idx].caret = self.tabs[idx]
                        .caret
                        .min(self.tabs[idx].text_content.chars().count());
                    touched += 1;
                }
            } else if let Ok(mut tab) = DocumentTab::from_file(path) {
                let updated = crate::lsp::apply_text_edits(&tab.text_content, &edits);
                if updated != tab.text_content {
                    tab.text_content = updated;
                    self.tabs.push(tab);
                    touched += 1;
                }
            }
        }
        if touched > 0 {
            self.note_edit(ctx);
            self.status_message = Some((
                self.i18n
                    .tf("lsp.applied_edits", &[("count", &touched.to_string())]),
                false,
            ));
        }
    }

    fn show_lsp_rename_modal(&mut self, ctx: &egui::Context) {
        let Some(mut state) = self.lsp_rename.take() else {
            return;
        };
        let mut keep_open = true;
        let mut submit = false;
        let title = self.i18n.t("edit.rename_symbol").to_owned();
        let cancel_label = self.i18n.t("unsaved.cancel").to_owned();
        let field_id = egui::Id::unique("lsp_rename_input");
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(300.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut state.input)
                        .id(field_id)
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut state.focus) {
                    resp.request_focus();
                }
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    keep_open = false;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let valid = !state.input.trim().is_empty() && state.input.trim() != state.original;
                    if ui
                        .add_enabled(valid, egui::Button::new(self.i18n.t("edit.rename_symbol")))
                        .clicked()
                    {
                        submit = true;
                    }
                    if ui.button(&cancel_label).clicked() {
                        keep_open = false;
                    }
                });
            });
        if submit {
            let new_name = state.input.trim().to_owned();
            if !new_name.is_empty() && new_name != state.original {
                let waker = Self::lsp_waker(ctx);
                if let Some(root) = self.lsp_root()
                    && let Some(id) = self.lsp.request_rename(
                        &state.path,
                        state.language,
                        &root,
                        state.line,
                        state.col,
                        &new_name,
                        &waker,
                    )
                {
                    self.pending_lsp_rename = Some(id);
                } else {
                    self.status_message = Some((self.i18n.t("lsp.no_server").to_owned(), true));
                }
            }
            self.editor_request.focus = true;
        } else if keep_open {
            self.lsp_rename = Some(state);
        } else {
            self.editor_request.focus = true;
        }
    }

    fn show_lsp_actions_modal(&mut self, ctx: &egui::Context) {
        let Some(actions) = self.lsp_actions.take() else {
            return;
        };
        let mut keep_open = true;
        let mut chosen: Option<crate::lsp::WorkspaceEdit> = None;
        let title = self.i18n.t("edit.quick_fix").to_owned();
        let cancel_label = self.i18n.t("unsaved.cancel").to_owned();
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    keep_open = false;
                }
                for action in &actions {
                    if ui
                        .add(
                            egui::Button::new(&action.title)
                                .min_size(egui::vec2(ui.available_width(), 0.0)),
                        )
                        .clicked()
                    {
                        chosen = Some(action.edit.clone());
                        keep_open = false;
                    }
                }
                ui.add_space(6.0);
                if ui.button(&cancel_label).clicked() {
                    keep_open = false;
                }
            });
        if let Some(edit) = chosen {
            self.apply_workspace_edit(ctx, edit);
            self.editor_request.focus = true;
        } else if keep_open {
            self.lsp_actions = Some(actions);
        } else {
            self.editor_request.focus = true;
        }
    }

    /// Lists every whole-word use of the identifier at `at` (else the
    /// caret's) in the open folder, in the Find in Files panel.
    pub fn find_references(&mut self, ctx: &egui::Context, at: Option<usize>) {
        let Some((name, _)) = self.navigation_word(ctx, at) else { return };
        self.search.visible = true;
        self.search.query = name;
        self.search.case_sensitive = true;
        self.search.whole_word = true;
        if let Some(root) = self.explorer.as_ref().map(|e| e.root().to_path_buf()) {
            self.search.start(ctx, root);
        }
    }

    pub fn open_goto(&mut self) {
        self.goto.visible = true;
        self.goto.focus = true;
        self.goto.input.clear();
    }

    pub fn goto_line(&mut self, line: usize) {
        self.git_graph = None;
        self.diff_view = None;
        let index = find::line_start(&self.active_tab().text_content, line);
        self.goto.visible = false;
        self.editor_request.focus = true;
        self.editor_request.goto = Some(index);
        self.editor_request.reveal = Some((index, index));
    }

    pub fn close_find(&mut self) {
        self.find.visible = false;
        self.find.current = None;
        self.find.matches.clear();
        self.editor_request.focus = true;
    }

    fn refresh_find_matches(&mut self) {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let tab = &self.tabs[self.active_tab_index];
        let tab_id = tab.id;
        let text_len = tab.text_content.len();
        let mut hasher = DefaultHasher::new();
        tab.text_content.hash(&mut hasher);
        let text_hash = hasher.finish();
        let unchanged = self.find.cache_key.as_ref().is_some_and(
            |&(cached_id, len, hash, ref q, cs)| {
                cached_id == tab_id
                    && len == text_len
                    && hash == text_hash
                    && q == &self.find.query
                    && cs == self.find.case_sensitive
            },
        );
        if unchanged {
            return;
        }
        self.find.matches = find::find_all(
            &self.tabs[self.active_tab_index].text_content,
            &self.find.query,
            self.find.case_sensitive,
        );
        self.find.cache_key = Some((
            tab_id,
            text_len,
            text_hash,
            self.find.query.clone(),
            self.find.case_sensitive,
        ));
        let matches = &self.find.matches;
        self.find.current = self.find.current.filter(|c| matches.contains(c));
    }

    /// Jumps to the next or previous match, wrapping around.
    pub fn find_step(&mut self, ctx: &egui::Context, action: FindAction) {
        self.refresh_find_matches();
        let caret = self.editor_selection(ctx).map(|(a, _)| a);
        let (after, before) = match self.find.current {
            Some((start, end)) => (end, start),
            None => {
                let from = self.find.anchor.or(caret).unwrap_or(0);
                (from, from)
            }
        };
        let found = match action {
            FindAction::Prev => find::prev_match(&self.find.matches, before),
            // Typing refines the match under the caret instead of skipping it.
            FindAction::Refresh => find::next_match(&self.find.matches, before),
            _ => find::next_match(&self.find.matches, after),
        };
        self.find.current = found;
        self.find.anchor = None;
        self.editor_request.reveal = found;
    }

    pub fn replace_current(&mut self, ctx: &egui::Context) {
        self.refresh_find_matches();
        if let Some(current) = self.find.current {
            let with = self.find.replacement.clone();
            let index = self.active_tab_index;
            find::replace_range(&mut self.tabs[index].text_content, current, &with);
            self.find.current = None;
            self.find.anchor = Some(current.0 + with.chars().count());
        }
        self.find_step(ctx, FindAction::Next);
    }

    pub fn replace_all(&mut self) {
        let index = self.active_tab_index;
        let (text, count) = find::replace_all(
            &self.tabs[index].text_content,
            &self.find.query,
            &self.find.replacement,
            self.find.case_sensitive,
        );
        if count > 0 {
            self.tabs[index].text_content = text;
        }
        self.find.current = None;
        self.find.matches.clear();
        self.status_message = Some((
            self.i18n.tf("msg.replaced", &[("count", &count.to_string())]),
            false,
        ));
    }

    fn apply_find_action(&mut self, ctx: &egui::Context, action: FindAction) {
        match action {
            FindAction::Close => self.close_find(),
            FindAction::Replace => self.replace_current(ctx),
            FindAction::ReplaceAll => self.replace_all(),
            step => self.find_step(ctx, step),
        }
    }

    /// Whether the text editor itself is active (not hidden behind Welcome,
    /// Git Graph, or Diff View). Shared by shortcuts and menus.
    pub(crate) fn editor_is_active(&self) -> bool {
        !self.show_welcome && self.git_graph.is_none() && self.diff_view.is_none()
    }

    /// Runs the action of a keyboard shortcut. Ignored while a dialog waits
    /// for an answer.
    pub fn apply_shortcut(&mut self, ctx: &egui::Context, action: ShortcutAction) {
        if self.pending_action.is_some()
            || self.show_about_modal
            || self.git_confirm.is_some()
            || self.pending_delete.is_some()
            || self.lsp_rename.is_some()
            || self.lsp_actions.is_some()
        {
            return;
        }
        let agent_focused = self.show_agent && crate::agent_panel::input_has_focus(ctx);
        if (!self.editor_is_active() || agent_focused) && action.needs_editor() {
            return;
        }
        match action {
            ShortcutAction::NewTab => self.open_new_tab(),
            ShortcutAction::NewWindow => self.open_new_window(),
            ShortcutAction::NewFile => {
                self.new_file();
            }
            ShortcutAction::CloseTab => self.trigger_close_tab(self.active_tab_index),
            ShortcutAction::OpenFile => self.trigger_open_file(),
            ShortcutAction::OpenFolder => self.trigger_open_folder(),
            // Nothing to save on the start page.
            ShortcutAction::Save | ShortcutAction::SaveAs if self.show_welcome => {}
            ShortcutAction::Save => {
                self.save();
            }
            ShortcutAction::SaveAs => {
                self.save_as();
            }
            ShortcutAction::Exit => self.trigger_exit(ctx),
            ShortcutAction::ToggleSidebar => self.toggle_sidebar(),
            ShortcutAction::SourceControl => self.toggle_source_control(),
            ShortcutAction::Blame => self.show_blame = !self.show_blame,
            ShortcutAction::GitGraph => self.toggle_git_graph(ctx),
            ShortcutAction::DiffWithHead => self.toggle_diff_view(ctx, Against::Head),
            ShortcutAction::DiffWithFile => self.pick_and_diff_file(ctx),
            ShortcutAction::NextTab => {
                self.active_tab_index = (self.active_tab_index + 1) % self.tabs.len();
            }
            ShortcutAction::GotoLine => self.open_goto(),
            ShortcutAction::Prettify => self.prettify_document_async(ctx),
            ShortcutAction::ZenMode => self.toggle_zen_mode(ctx),
            ShortcutAction::MarkdownPreview => self.toggle_markdown_preview(),
            ShortcutAction::ToggleConsole => self.toggle_console(ctx),
            ShortcutAction::NewConsole => self.new_console(ctx),
            ShortcutAction::ToggleProblems => self.show_problems = !self.show_problems,
            ShortcutAction::ToggleGitLog => self.show_git_log = !self.show_git_log,
            ShortcutAction::ToggleAgent => self.toggle_agent_panel(ctx),
            ShortcutAction::NewAgentSession => self.new_agent_session(ctx),
            ShortcutAction::AddSelectionToAgent => self.add_selection_to_agent(ctx),
            ShortcutAction::FindInFiles => self.open_search(ctx),
            ShortcutAction::Find => self.open_find(ctx, false),
            ShortcutAction::Replace => self.open_find(ctx, true),
            ShortcutAction::FindNext => self.find_step(ctx, FindAction::Next),
            ShortcutAction::FindPrev => self.find_step(ctx, FindAction::Prev),
            ShortcutAction::PrevHeading => self.step_heading(false),
            ShortcutAction::NextHeading => self.step_heading(true),
            ShortcutAction::GotoSymbol => self.open_symbol_picker(),
            ShortcutAction::CommandPalette => self.open_palette(PaletteMode::Commands),
            ShortcutAction::QuickOpen => self.open_palette(PaletteMode::Files),
            ShortcutAction::ZoomIn => self.zoom(1),
            ShortcutAction::ZoomOut => self.zoom(-1),
            ShortcutAction::ZoomReset => self.reset_zoom(),
            ShortcutAction::AutoSave => self.toggle_auto_save(),
            ShortcutAction::OpenSettings => self.show_settings = !self.show_settings,
            ShortcutAction::SplitEditor => self.toggle_split(),
            ShortcutAction::SelectTheme(id) => self.theme = id,
            ShortcutAction::GotoDefinition => self.goto_definition(ctx, None),
            ShortcutAction::FindReferences => self.find_references(ctx, None),
            ShortcutAction::RenameSymbol => self.open_rename_symbol(ctx, None),
            ShortcutAction::CodeAction => self.trigger_code_actions(ctx, None),
            ShortcutAction::MoveLineUp => {
                self.edit_lines(ctx, |text, sel| line_ops::move_lines(text, sel, true));
            }
            ShortcutAction::MoveLineDown => {
                self.edit_lines(ctx, |text, sel| line_ops::move_lines(text, sel, false));
            }
            ShortcutAction::CopyLineUp => {
                self.edit_lines(ctx, |text, sel| Some(line_ops::copy_lines(text, sel, true)));
            }
            ShortcutAction::CopyLineDown => {
                self.edit_lines(ctx, |text, sel| Some(line_ops::copy_lines(text, sel, false)));
            }
            ShortcutAction::DeleteLine => {
                self.edit_lines(ctx, |text, sel| Some(line_ops::delete_lines(text, sel)));
            }
            ShortcutAction::ToggleComment => self.toggle_comment(ctx),
            ShortcutAction::SelectNextMatch => self.select_next_match(ctx),
            ShortcutAction::SortLinesAsc => {
                self.edit_lines(ctx, |text, sel| line_ops::sort_lines(text, sel, true));
            }
            ShortcutAction::SortLinesDesc => {
                self.edit_lines(ctx, |text, sel| line_ops::sort_lines(text, sel, false));
            }
            ShortcutAction::TransformUppercase => {
                self.edit_lines(ctx, |text, sel| line_ops::transform_case(text, sel, true));
            }
            ShortcutAction::TransformLowercase => {
                self.edit_lines(ctx, |text, sel| line_ops::transform_case(text, sel, false));
            }
            ShortcutAction::JoinLines => {
                self.edit_lines(ctx, line_ops::join_lines);
            }
            ShortcutAction::TrimTrailingWhitespace => {
                if let Some(trimmed) =
                    line_ops::trim_trailing_whitespace(&self.active_tab().text_content)
                {
                    let tab = self.active_tab_mut();
                    tab.text_content = trimmed;
                    tab.caret = tab.caret.min(tab.text_content.chars().count());
                    self.note_edit(ctx);
                }
            }
            ShortcutAction::NextGitChange => self.jump_git_change(ctx, true),
            ShortcutAction::PrevGitChange => self.jump_git_change(ctx, false),
            ShortcutAction::GoToBracket => self.go_to_bracket(ctx),
            ShortcutAction::Fold => self.fold_at_caret(ctx, true),
            ShortcutAction::Unfold => self.fold_at_caret(ctx, false),
            ShortcutAction::FoldAll => {
                let tab = self.active_tab_mut();
                tab.sync_folds();
                for (header, _) in tab.foldable.clone() {
                    tab.folds.fold(header);
                }
                self.keep_caret_visible(ctx);
            }
            ShortcutAction::UnfoldAll => self.active_tab_mut().folds.clear(),
            ShortcutAction::PrevTab => {
                self.active_tab_index =
                    (self.active_tab_index + self.tabs.len() - 1) % self.tabs.len();
            }
        }
    }

    pub fn open_new_tab(&mut self) {
        // The blank tab under the start page becomes the new file.
        if self.show_welcome && self.active_tab().is_pristine() {
            self.leave_welcome();
            return;
        }
        self.leave_welcome();
        self.tabs.push(DocumentTab::default_new());
        self.active_tab_index = self.tabs.len() - 1;
    }

    /// File > New Window: starts another copy of the editor, in its own
    /// process, sharing nothing with this window, which is left as it was.
    pub fn open_new_window(&mut self) {
        self.open_new_window_with(|| new_window_command().and_then(spawn_window));
    }

    /// [`Self::open_new_window`] with `spawn` starting the copy; a failure
    /// is reported in the status bar.
    fn open_new_window_with(&mut self, spawn: impl FnOnce() -> std::io::Result<()>) {
        if let Err(err) = spawn() {
            let message = self
                .i18n
                .tf("msg.new_window_failed", &[("error", &err.to_string())]);
            self.status_message = Some((message, true));
        }
    }

    pub fn open_file_in_tab(&mut self, path: PathBuf) {
        self.git_graph = None;
        self.diff_view = None;
        if let Some(index) = self
            .tabs
            .iter()
            .position(|t| t.current_path.as_ref() == Some(&path))
        {
            self.leave_welcome();
            self.active_tab_index = index;
            self.status_message = Some((self.i18n.t("msg.already_open").to_owned(), false));
            self.history.record(path, EntryKind::File);
            return;
        }

        if self.active_tab().is_pristine() {
            self.load_file(path.clone());
            // Only a file actually read leaves the start page.
            if self.active_tab().current_path.as_ref() == Some(&path) {
                self.leave_welcome();
            }
        } else {
            match DocumentTab::from_file(path.clone()) {
                Ok(tab) => {
                    self.leave_welcome();
                    let exceeds = text_content_exceeds_highlight_limit(&tab.text_content);
                    self.tabs.push(tab);
                    self.active_tab_index = self.tabs.len() - 1;
                    self.history.record(path, EntryKind::File);
                    self.status_message = Some((
                        if exceeds {
                            self.i18n.t("msg.too_large").to_owned()
                        } else {
                            self.i18n.t("msg.opened").to_owned()
                        },
                        false,
                    ));
                }
                Err(err) => {
                    self.status_message = Some((self.open_failed_message(&err), true));
                }
            }
        }
    }

    pub fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if let Some(path) = self.tabs[index].current_path.clone() {
            self.lsp.close_document(&path);
        }
        if self.tabs.len() <= 1 {
            self.tabs[0] = DocumentTab::default_new();
            self.active_tab_index = 0;
            self.hunk_popup = None;
            self.diff_view = None;
            if matches!(self.pending_action, Some(PendingAction::CloseTab(_))) {
                self.pending_action = None;
            }
            self.show_welcome_page();
        } else {
            self.tabs.remove(index);
            if self.active_tab_index > index {
                self.active_tab_index -= 1;
            } else if self.active_tab_index >= self.tabs.len() {
                self.active_tab_index = self.tabs.len() - 1;
            }
            if let Some(PendingAction::CloseTab(target)) = self.pending_action {
                self.pending_action = if target == index {
                    None
                } else if target > index {
                    Some(PendingAction::CloseTab(target - 1))
                } else {
                    Some(PendingAction::CloseTab(target))
                };
            }
            if let Some(popup) = &mut self.hunk_popup {
                if popup.tab == index {
                    self.hunk_popup = None;
                } else if popup.tab > index {
                    popup.tab -= 1;
                }
            }
            if let Some(diff) = &mut self.diff_view {
                if diff.tab == index {
                    self.diff_view = None;
                } else if diff.tab > index {
                    diff.tab -= 1;
                }
            }
        }
    }

    /// Closes every tab `close` selects, except those with unsaved changes,
    /// which stay so no edit is lost. If the active tab goes, the nearest
    /// survivor at or after `fallback` becomes active. Closing everything
    /// leaves one blank tab.
    pub fn close_tabs_where(&mut self, fallback: usize, close: impl Fn(usize, &DocumentTab) -> bool) {
        let keep: Vec<bool> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| t.is_dirty() || !close(i, t))
            .collect();
        for (i, tab) in self.tabs.iter().enumerate() {
            if !keep[i]
                && let Some(path) = tab.current_path.as_deref()
            {
                self.lsp.close_document(path);
            }
        }
        if !keep.contains(&true) {
            self.tabs = vec![DocumentTab::default_new()];
            self.active_tab_index = 0;
            self.hunk_popup = None;
            self.diff_view = None;
            if matches!(self.pending_action, Some(PendingAction::CloseTab(_))) {
                self.pending_action = None;
            }
            self.show_welcome_page();
            return;
        }
        let new_index = |old: usize| keep[..old].iter().filter(|k| **k).count();
        let target = if keep.get(self.active_tab_index) == Some(&true) {
            self.active_tab_index
        } else {
            (fallback..keep.len())
                .find(|&i| keep[i])
                .or_else(|| keep.iter().rposition(|k| *k))
                .unwrap_or(0)
        };
        self.active_tab_index = new_index(target);
        if let Some(PendingAction::CloseTab(old)) = self.pending_action {
            self.pending_action = keep
                .get(old)
                .copied()
                .filter(|k| *k)
                .map(|_| PendingAction::CloseTab(new_index(old)));
        }
        if let Some(popup) = &mut self.hunk_popup {
            if keep.get(popup.tab) == Some(&true) {
                popup.tab = new_index(popup.tab);
            } else {
                self.hunk_popup = None;
            }
        }
        if let Some(diff) = &mut self.diff_view {
            if keep.get(diff.tab) == Some(&true) {
                diff.tab = new_index(diff.tab);
            } else {
                self.diff_view = None;
            }
        }
        let mut flags = keep.into_iter();
        self.tabs.retain(|_| flags.next().unwrap_or(true));
    }

    /// Jumps to the next (`forward = true`) or previous git diff hunk in the
    /// active tab, wrapping at document ends.
    pub(crate) fn jump_git_change(&mut self, ctx: &egui::Context, forward: bool) {
        let current = self
            .hunk_popup
            .as_ref()
            .filter(|p| p.tab == self.active_tab_index)
            .map(|p| p.line)
            .or_else(|| self.caret_position(ctx).map(|(line, _)| line))
            .unwrap_or(1);
        let Some(target) = self.active_tab().line_marks.step_hunk(current, forward) else {
            return;
        };
        if let Some(popup) = self.hunk_popup.as_mut()
            && popup.tab == self.active_tab_index
        {
            popup.line = target;
        }
        self.goto_line(target);
    }

    /// Runs a file operation asked for in the Explorer. A delete only
    /// stores the path: the user confirms it first.
    pub fn apply_explorer_action(&mut self, action: ExplorerAction) {
        match action {
            ExplorerAction::Create { dir, name, folder } => {
                let made = if folder {
                    file_ops::create_dir(&dir, &name)
                } else {
                    file_ops::create_file(&dir, &name)
                };
                match made {
                    Ok(path) => {
                        self.after_file_op();
                        if let Some(explorer) = self.explorer.as_mut() {
                            let mut cur = path.parent();
                            while let Some(ancestor) = cur {
                                if ancestor == dir.as_path() || !ancestor.starts_with(&dir) {
                                    break;
                                }
                                explorer.expand(ancestor);
                                cur = ancestor.parent();
                            }
                            if folder {
                                explorer.expand(&path);
                            }
                        }
                        if !folder {
                            self.open_file_in_tab(path);
                        }
                    }
                    Err(err) => self.file_op_failed(&dir.join(&name), &err),
                }
            }
            ExplorerAction::Rename { from, name } => match file_ops::rename(&from, &name) {
                Ok(to) => {
                    self.rebase_tabs(&from, &to);
                    if let Some(explorer) = self.explorer.as_mut() {
                        explorer.rebase_expanded(&from, &to);
                    }
                    self.after_file_op();
                }
                Err(err) => self.file_op_failed(&from, &err),
            },
            ExplorerAction::Delete(path) => self.pending_delete = Some(path),
            ExplorerAction::Reveal(path) => {
                if let Err(err) = file_ops::reveal(&path) {
                    self.file_op_failed(&path, &err);
                }
            }
        }
    }

    /// Points the tabs open at or under `from` to the same files under
    /// `to`. Their text, undo and bookmarks stay; the language follows a
    /// new extension unless the user picked one, and git is asked for the
    /// new path's HEAD copy.
    pub fn rebase_tabs(&mut self, from: &Path, to: &Path) {
        let mut closed = Vec::new();
        for tab in &mut self.tabs {
            let Some(old_path) = tab.current_path.as_deref() else { continue };
            let Some(path) = file_ops::rebase(old_path, from, to) else {
                continue;
            };
            closed.push(old_path.to_path_buf());
            if tab.language_override.is_none() {
                tab.active_language = Language::from_path(&path);
            }
            tab.disk_stamp = disk_stamp(&path);
            tab.git_base = None;
            tab.marks_text = None;
            tab.current_path = Some(path);
        }
        for old_path in closed {
            self.lsp.close_document(&old_path);
        }
    }

    /// Closes the tabs of files at or under `path` (just moved to the
    /// Trash). Tabs with unsaved changes stay, so saving brings them back.
    pub fn close_tabs_under(&mut self, path: &Path) {
        let fallback = self.active_tab_index;
        self.close_tabs_where(fallback, |_, tab| {
            tab.current_path.as_deref().is_some_and(|p| p.starts_with(path))
        });
    }

    /// Asks before moving `pending_delete` to the Trash.
    fn show_delete_confirm(&mut self, ctx: &egui::Context) {
        let Some(path) = &self.pending_delete else { return };
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // A link to a folder is removed as a link, not as a folder.
        let folder = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
        let key = if folder {
            "explorer.delete_folder_message"
        } else {
            "explorer.delete_file_message"
        };
        let message = self.i18n.tf(key, &[("name", &name)]);
        let answer = modals::show_confirm_modal(
            ctx,
            self.i18n.t("explorer.delete_title"),
            &message,
            self.i18n.t("explorer.delete_confirm"),
            self.i18n.t("unsaved.cancel"),
        );
        match answer {
            Some(true) => {
                if let Some(path) = self.pending_delete.take() {
                    match file_ops::move_to_trash(&path) {
                        Ok(()) => {
                            self.close_tabs_under(&path);
                            self.after_file_op();
                        }
                        Err(err) => self.file_op_failed(&path, &err),
                    }
                }
            }
            Some(false) => self.pending_delete = None,
            None => {}
        }
    }

    /// The tree and git status after a file was created, renamed or removed.
    fn after_file_op(&mut self) {
        if let Some(explorer) = self.explorer.as_mut() {
            explorer.refresh();
        }
        self.git.request_refresh();
    }

    fn file_op_failed(&mut self, path: &Path, error: &std::io::Error) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let message = self
            .i18n
            .tf("explorer.op_failed", &[("name", &name), ("error", &error.to_string())]);
        self.status_message = Some((message, true));
    }

    pub fn trigger_close_tab(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get(index) {
            if tab.is_dirty() {
                self.pending_action = Some(PendingAction::CloseTab(index));
            } else {
                self.close_tab(index);
            }
        }
    }

    pub fn load_file(&mut self, path: PathBuf) {
        match read_document(&path) {
            Ok((content, stamp)) => {
                let exceeds_limit = text_content_exceeds_highlight_limit(&content);
                let tab = self.active_tab_mut();
                tab.text_content = content.clone();
                tab.saved_content = content;
                tab.disk_stamp = stamp;
                tab.disk_conflict = false;
                tab.active_language = Language::from_path(&path);
                tab.current_path = Some(path.clone());
                self.history.record(path, EntryKind::File);
                self.status_message = Some((
                    if exceeds_limit {
                        self.i18n.t("msg.too_large").to_owned()
                    } else {
                        self.i18n.t("msg.opened").to_owned()
                    },
                    false,
                ));
            }
            Err(err) => {
                self.status_message = Some((self.open_failed_message(&err), true));
            }
        }
    }

    /// The status bar's message for a file that could not be read.
    pub(crate) fn open_failed_message(&self, error: &std::io::Error) -> String {
        if error.kind() == std::io::ErrorKind::FileTooLarge {
            let limit = (MAX_OPEN_BYTES / (1024 * 1024)).to_string();
            self.i18n.tf("msg.file_too_big", &[("limit", &limit)])
        } else {
            self.i18n
                .tf("msg.open_failed", &[("error", &error.to_string())])
        }
    }

    pub fn save_tab(&mut self, index: usize) -> bool {
        self.save_tab_with(index, pick_save_path)
    }

    /// [`Self::save_tab`] with the save dialog replaced by `pick_path`, which
    /// returns `None` when the user cancels.
    fn save_tab_with(
        &mut self,
        index: usize,
        pick_path: impl FnOnce(&DocumentTab) -> Option<PathBuf>,
    ) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        if self.tabs[index].current_path.is_some() {
            // Never overwrite what another program wrote unasked: the
            // conflict dialog decides, then the user saves again.
            if self.tabs[index].changed_on_disk() {
                let tab = &mut self.tabs[index];
                tab.disk_conflict = true;
                let name = tab.file_display_name(self.i18n.t("doc.untitled"));
                self.status_message =
                    Some((self.i18n.tf("msg.changed_on_disk", &[("name", &name)]), true));
                return false;
            }
            let warning = self.prepare_for_save(index);
            match self.tabs[index].save() {
                Ok(_) => {
                    if let Some(path) = self.tabs[index].current_path.as_deref() {
                        self.lsp.save_document(path, &self.tabs[index].text_content);
                    }
                    self.status_message = Some(self.saved_message(warning));
                    self.git.request_refresh();
                    true
                }
                Err(err) => {
                    self.status_message = Some((self.i18n.tf("msg.save_failed", &[("error", &err.to_string())]), true));
                    false
                }
            }
        } else {
            let old_idx = self.active_tab_index;
            self.active_tab_index = index;
            let result = self.save_as_with(pick_path);
            self.active_tab_index = old_idx;
            result
        }
    }

    /// What an explicit save does to the text first, by the editor
    /// settings: trim trailing whitespace, then run the formatter. The tab's
    /// text is changed in place so the editor shows what gets written.
    /// Returns a warning for the status bar when the formatter failed; the
    /// file is then saved as it is. Auto-save never calls this: it would
    /// strip a space the user just typed.
    fn prepare_for_save(&mut self, index: usize) -> Option<String> {
        let settings = self.editor_settings;
        let cwd = self.format_cwd(index);
        let tab = &mut self.tabs[index];
        if settings.trim_trailing_whitespace
            && let Some(text) = line_ops::trim_trailing_whitespace(&tab.text_content)
        {
            tab.text_content = text;
        }
        if !settings.format_on_save {
            return None;
        }
        let language = tab.effective_language();
        if !prettify::supports(language) {
            return None;
        }
        match prettify::prettify_in(language, &tab.text_content, cwd.as_deref()) {
            Ok(text) => {
                if text != tab.text_content {
                    tab.text_content = text;
                }
                None
            }
            Err(error) => Some(self.i18n.tf("msg.prettify_failed", &[("error", &error)])),
        }
    }

    /// The status line after a successful write: the formatter's warning
    /// when there is one, so it is not lost behind "Saved".
    fn saved_message(&self, warning: Option<String>) -> (String, bool) {
        match warning {
            Some(warning) => (warning, true),
            None => (self.i18n.t("msg.saved").to_owned(), false),
        }
    }

    pub fn save(&mut self) -> bool {
        self.save_tab(self.active_tab_index)
    }

    pub fn save_as(&mut self) -> bool {
        self.save_as_with(pick_save_path)
    }

    fn save_as_with(&mut self, pick_path: impl FnOnce(&DocumentTab) -> Option<PathBuf>) -> bool {
        if let Some(path) = pick_path(self.active_tab()) {
            // The formatter goes by the language the tab will have once it is
            // saved here; put the old language and text back if the write fails.
            let previous_language = self.active_tab().active_language;
            let previous_text = self.active_tab().text_content.clone();
            let previous_path = self.active_tab().current_path.clone();
            self.active_tab_mut().active_language = Language::from_path(&path);
            let warning = self.prepare_for_save(self.active_tab_index);
            let text_to_save = self.active_tab().text_content.clone();
            match file_ops::write_atomic(&path, &text_to_save) {
                Ok(_) => {
                    if let Some(old_path) = previous_path.as_deref()
                        && old_path != path.as_path()
                    {
                        self.lsp.close_document(old_path);
                    }
                    let active = self.active_tab_mut();
                    active.saved_content = active.text_content.clone();
                    active.disk_stamp = disk_stamp(&path);
                    active.disk_conflict = false;
                    active.active_language = Language::from_path(&path);
                    active.current_path = Some(path.clone());
                    active.git_base = None;
                    active.marks_text = None;
                    active.line_marks = LineMarks::default();
                    self.lsp.save_document(&path, &text_to_save);
                    self.history.record(path, EntryKind::File);
                    self.git.request_refresh();
                    if let Some(explorer) = &mut self.explorer {
                        explorer.refresh();
                    }
                    self.status_message = Some(self.saved_message(warning));
                    true
                }
                Err(err) => {
                    let active = self.active_tab_mut();
                    active.active_language = previous_language;
                    active.text_content = previous_text;
                    self.status_message = Some((self.i18n.tf("msg.save_failed", &[("error", &err.to_string())]), true));
                    false
                }
            }
        } else {
            false
        }
    }

    /// File > Auto Save: turns saving after the typing pauses on or off,
    /// and forgets a wait that was already running.
    pub fn toggle_auto_save(&mut self) {
        self.auto_save = !self.auto_save;
        self.autosave_due = None;
        // Turning it on with edits already made starts their pause on the
        // next frame, instead of waiting for the next edit.
        self.autosave_dirty = false;
    }

    /// Notes that the document changed, so auto-save waits a whole pause
    /// again.
    pub(crate) fn note_edit(&mut self, ctx: &egui::Context) {
        if !self.auto_save {
            return;
        }
        let now = ctx.input(|input| input.time);
        self.autosave_due = Some(now + AUTOSAVE_SECS);
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(AUTOSAVE_SECS));
    }

    /// Auto Save: once the typing pauses, every dirty file with a path of
    /// its own is written; so is every one of them when the window loses
    /// focus.
    ///
    /// A file another program changed is left alone: overwriting it is the
    /// conflict dialog's job, not auto-save's.
    pub fn autosave(&mut self, ctx: &egui::Context) {
        if !self.auto_save {
            self.autosave_due = None;
            self.autosave_dirty = self.tabs.iter().any(DocumentTab::is_dirty);
            self.was_focused = ctx.input(|input| input.focused);
            return;
        }
        let (now, focused) = ctx.input(|input| (input.time, input.focused));
        let dirty = self.tabs.iter().any(DocumentTab::is_dirty);
        // An edit that did not come through the editor (Find and Replace,
        // Prettify) starts the pause too.
        if dirty && !self.autosave_dirty {
            self.note_edit(ctx);
        }
        self.autosave_dirty = dirty;
        if self.was_focused && !focused {
            self.autosave_now();
        }
        self.was_focused = focused;
        let Some(due) = self.autosave_due else { return };
        if now < due {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(due - now));
            return;
        }
        self.autosave_due = None;
        self.autosave_now();
    }

    /// Writes every tab auto-save handles. Returns whether any was written.
    fn autosave_now(&mut self) -> bool {
        let mut saved = false;
        for index in 0..self.tabs.len() {
            let tab = &self.tabs[index];
            let agent_pending = tab.current_path.as_deref().is_some_and(|p| {
                self.agent.edits.iter().any(|e| {
                    e == p || p.canonicalize().ok().as_deref() == Some(e.as_path())
                })
            });
            let quiet = tab.current_path.is_some()
                && tab.is_dirty()
                && !tab.disk_conflict
                && !agent_pending
                && !tab.changed_on_disk();
            if !quiet {
                continue;
            }
            match self.tabs[index].save() {
                Ok(()) => {
                    if let Some(path) = self.tabs[index].current_path.as_deref() {
                        self.lsp.save_document(path, &self.tabs[index].text_content);
                    }
                    saved = true;
                }
                Err(err) => {
                    let message =
                        self.i18n.tf("msg.save_failed", &[("error", &err.to_string())]);
                    self.status_message = Some((message, true));
                }
            }
        }
        if saved {
            self.git.request_refresh();
        }
        saved
    }

    pub fn trigger_open_file(&mut self) {
        self.pick_and_open_file();
    }

    pub fn pick_and_open_file(&mut self) {
        if let Some(path) = rfd::FileDialog::new().pick_file() {
            self.open_file_in_tab(path);
        }
    }

    pub fn trigger_open_folder(&mut self) {
        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
            self.open_folder(folder);
        }
    }

    /// Shows `folder` in the Explorer sidebar and records it in the history.
    ///
    /// The new folder starts clean: saved tabs of the old one are closed
    /// (unsaved ones stay, so no work is lost), the diff view closes with the
    /// tab it showed, and Search in Files forgets its query, options and
    /// results.
    pub fn open_folder(&mut self, folder: PathBuf) {
        self.agent_workspace_changing(&folder);
        self.lsp.shutdown_all();
        self.pending_lsp_def = None;
        self.pending_lsp_hover = None;
        self.pending_lsp_rename = None;
        self.pending_lsp_actions = None;
        self.lsp_rename = None;
        self.lsp_actions = None;
        self.lsp_hover_text = None;
        self.last_hover_target = None;
        self.pending_format = None;
        self.close_diff_view();
        self.close_tabs_where(0, |_, _| true);
        self.search.stop();
        self.search = SearchState::default();
        self.leave_welcome();
        self.history.record(folder.clone(), EntryKind::Folder);
        self.explorer = Some(Explorer::new(folder));
        self.show_sidebar = true;
        self.sidebar_view = SidebarView::Explorer;
        self.status_message = Some((self.i18n.t("msg.folder_opened").to_owned(), false));
    }

    /// File → New File…: opens the Explorer's name field for a new file in
    /// the active file's folder, or in the workspace root when the active
    /// tab has no file inside the workspace. Enter creates and opens it, as
    /// the Explorer's own New File does. False without a workspace.
    pub fn new_file_in_active_folder(&mut self) -> bool {
        let Some(root) = self.explorer.as_ref().map(|e| e.root().to_path_buf()) else {
            return false;
        };
        let folder = self
            .active_tab()
            .current_path
            .as_deref()
            .and_then(Path::parent)
            .filter(|parent| parent.starts_with(&root) && parent.is_dir())
            .map_or(root, Path::to_path_buf);
        self.show_sidebar = true;
        self.sidebar_view = SidebarView::Explorer;
        if let Some(explorer) = &mut self.explorer {
            explorer.begin_new(folder, false);
        }
        true
    }

    /// File → New File… / Command Palette: uses the Explorer's inline name
    /// field when a folder is open, or asks where to create and open a new
    /// file when no workspace is open.
    pub fn new_file(&mut self) -> bool {
        self.new_file_with(pick_save_path)
    }

    fn new_file_with(&mut self, pick_path: impl FnOnce(&DocumentTab) -> Option<PathBuf>) -> bool {
        if self.new_file_in_active_folder() {
            return true;
        }
        let Some(path) = pick_path(self.active_tab()) else {
            return false;
        };
        if let Err(err) = fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            self.file_op_failed(&path, &err);
            return false;
        }
        self.open_file_in_tab(path);
        true
    }

    /// Opens what was dropped on the window: a folder becomes the workspace
    /// and every file opens in a tab.
    ///
    /// Folders go first, so the files dropped beside one land in its
    /// workspace instead of being closed again by the switch to it.
    pub fn open_dropped(&mut self, paths: Vec<PathBuf>) {
        let dropped = drop::Dropped::split(paths);
        if dropped.is_empty() {
            return;
        }
        for folder in dropped.folders {
            self.open_folder(folder);
        }
        for file in dropped.files {
            self.open_file_in_tab(file);
        }
    }

    /// Reopens an entry of File > Open Recent. One no longer there is
    /// dropped from the history, with an error in the status bar.
    pub fn open_recent(&mut self, entry: Entry) {
        if !entry.exists() {
            self.history.remove(&entry.path);
            let path = entry.path.display().to_string();
            let message = self.i18n.tf("msg.recent_missing", &[("path", &path)]);
            self.status_message = Some((message, true));
            return;
        }
        match entry.kind {
            EntryKind::File => self.open_file_in_tab(entry.path),
            EntryKind::Folder => self.open_folder(entry.path),
        }
    }

    pub fn toggle_explorer(&mut self) {
        if self.explorer.is_none() {
            self.trigger_open_folder();
        } else {
            self.toggle_view(SidebarView::Explorer);
        }
    }

    /// The Activity Bar's Source Control item: shows the view, or hides
    /// the sidebar when the view is already shown.
    pub fn toggle_source_control(&mut self) {
        self.toggle_view(SidebarView::SourceControl);
    }

    fn toggle_view(&mut self, view: SidebarView) {
        if self.show_sidebar && self.sidebar_view == view {
            self.show_sidebar = false;
        } else {
            self.show_sidebar = true;
            self.sidebar_view = view;
        }
    }

    /// Ctrl+B: hides the sidebar, or shows it with the view it had. With no
    /// folder open the Explorer asks for one.
    pub fn toggle_sidebar(&mut self) {
        if self.show_sidebar {
            self.show_sidebar = false;
        } else if self.sidebar_view == SidebarView::Explorer {
            self.toggle_explorer();
        } else {
            self.show_sidebar = true;
        }
    }

    /// Brings the start page back, closing the bars of the editor it hides.
    fn show_welcome_page(&mut self) {
        self.show_welcome = true;
        if self.find.visible {
            self.close_find();
        }
        self.goto.visible = false;
        self.symbol_picker.visible = false;
    }

    /// Leaves the start page for the editor, which gets the keyboard.
    fn leave_welcome(&mut self) {
        if std::mem::take(&mut self.show_welcome) {
            self.editor_request = EditorRequest { focus: true, ..Default::default() };
        }
    }

    pub fn trigger_open_specific_file(&mut self, path: PathBuf) {
        self.open_file_in_tab(path);
    }

    /// Intercepts native window close (`X` / Alt+F4) when unsaved tabs exist.
    pub(crate) fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close && self.any_dirty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending_action = Some(PendingAction::Exit);
        }
    }

    pub fn trigger_exit(&mut self, ctx: &egui::Context) {
        if self.any_dirty() {
            self.pending_action = Some(PendingAction::Exit);
        } else {
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    pub fn execute_pending_action(&mut self, ctx: &egui::Context, action: PendingAction) {
        match action {
            PendingAction::CloseTab(index) => {
                self.close_tab(index);
            }
            PendingAction::Exit => {
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    pub fn handle_modal_response(&mut self, ctx: &egui::Context, response: ModalResponse) {
        if let Some(action) = self.pending_action.take() {
            match response {
                ModalResponse::Save => {
                    let is_exit = action == PendingAction::Exit;
                    let (saved, target_idx) = match action {
                        PendingAction::CloseTab(idx) => (self.save_tab(idx), Some(idx)),
                        PendingAction::Exit => {
                            if let Some(idx) = self.tabs.iter().position(|t| t.is_dirty()) {
                                (self.save_tab(idx), Some(idx))
                            } else {
                                (true, None)
                            }
                        }
                    };
                    if saved {
                        if is_exit {
                            if self.any_dirty() {
                                self.pending_action = Some(PendingAction::Exit);
                            } else {
                                self.allow_close = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        } else {
                            self.execute_pending_action(ctx, action);
                        }
                    } else if let Some(idx) = target_idx
                        && self.tabs.get(idx).is_some_and(|t| t.disk_conflict)
                    {
                        self.active_tab_index = idx;
                    }
                }
                ModalResponse::Discard => {
                    if action == PendingAction::Exit {
                        if let Some(idx) = self.tabs.iter().position(|t| t.is_dirty()) {
                            let tab = &mut self.tabs[idx];
                            tab.text_content = tab.saved_content.clone();
                            tab.caret = tab.caret.min(tab.text_content.chars().count());
                        }
                        if self.any_dirty() {
                            self.pending_action = Some(PendingAction::Exit);
                        } else {
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    } else {
                        self.execute_pending_action(ctx, action);
                    }
                }
                ModalResponse::Cancel => {
                    // Action cancelled, do nothing
                }
            }
        }
    }

    /// Draws the tab strip and applies what the user clicked.
    pub fn render_tab_bar(&mut self, ui: &mut egui::Ui) -> tab_bar::TabBarResponse {
        let untitled = self.i18n.t("doc.untitled");
        let views: Vec<tab_bar::TabView> = self.tabs.iter().map(|t| t.tab_view(untitled)).collect();
        let labels = tab_bar::MenuLabels {
            close: self.i18n.t("file.close_tab"),
            close_others: self.i18n.t("tab.close_others"),
            close_to_right: self.i18n.t("tab.close_to_right"),
            close_saved: self.i18n.t("tab.close_saved"),
            file_history: self.i18n.t("history.file_history"),
            copy_path: self.i18n.t("tab.copy_path"),
        };
        let response = tab_bar::show(ui, &views, self.active_tab_index, &labels);
        match response.action {
            Some(tab_bar::TabBarAction::Select(index)) => {
                self.git_graph = None;
                self.diff_view = None;
                self.active_tab_index = index;
            }
            Some(tab_bar::TabBarAction::Close(index)) => self.trigger_close_tab(index),
            Some(tab_bar::TabBarAction::CloseOthers(index)) => {
                self.close_tabs_where(index, |i, _| i != index)
            }
            Some(tab_bar::TabBarAction::CloseToRight(index)) => {
                self.close_tabs_where(index, |i, _| i > index)
            }
            Some(tab_bar::TabBarAction::CloseSaved) => {
                self.close_tabs_where(self.active_tab_index, |_, _| true)
            }
            Some(tab_bar::TabBarAction::FileHistory(index)) => {
                if let Some(path) = self.tabs.get(index).and_then(|t| t.current_path.clone()) {
                    self.open_file_history(&ui.ctx().clone(), path);
                }
            }
            Some(tab_bar::TabBarAction::CopyPath(index)) => {
                if let Some(path) = self.tabs.get(index).and_then(|t| t.current_path.as_ref()) {
                    ui.ctx().copy_text(path.display().to_string());
                }
            }
            Some(tab_bar::TabBarAction::New) => self.open_new_tab(),
            None => {}
        }
        response
    }
}

/// The command that starts another copy of this editor.
fn new_window_command() -> std::io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.stdin(Stdio::null());
    Ok(command)
}

/// Runs `command` without waiting for it. A thread reaps the process when
/// it exits, so it never lingers as a zombie while this window is open.
fn spawn_window(mut command: Command) -> std::io::Result<()> {
    let mut child = command.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The history eframe kept from the last run; empty on the first.
fn saved_history(storage: Option<&dyn eframe::Storage>) -> History {
    storage
        .and_then(|storage| storage.get_string(HISTORY_KEY))
        .map(|text| History::from_storage(&text))
        .unwrap_or_default()
}

/// The folder and files open when the editor last quit; empty on the first
/// run.
fn saved_session(storage: Option<&dyn eframe::Storage>) -> Session {
    storage
        .and_then(|storage| storage.get_string(SESSION_KEY))
        .map(|text| Session::from_storage(&text))
        .unwrap_or_default()
}

/// The theme eframe kept from the last run; `System` on the first.
fn saved_theme(storage: Option<&dyn eframe::Storage>) -> ThemeId {
    storage
        .and_then(|storage| storage.get_string(THEME_KEY))
        .map(|slug| ThemeId::from_slug(&slug))
        .unwrap_or_default()
}

/// The font size eframe kept from the last run; the default on the first.
fn saved_font_size(storage: Option<&dyn eframe::Storage>) -> f32 {
    zoom::from_storage(
        storage
            .and_then(|storage| storage.get_string(FONT_SIZE_KEY))
            .as_deref(),
    )
}

/// Whether auto-save was on when eframe last saved; off on the first run.
fn saved_auto_save(storage: Option<&dyn eframe::Storage>) -> bool {
    storage
        .and_then(|storage| storage.get_string(AUTO_SAVE_KEY))
        .is_some_and(|text| text == "true")
}

/// The editor settings eframe last saved; the defaults on the first run.
fn saved_editor_settings(storage: Option<&dyn eframe::Storage>) -> EditorSettings {
    let text = storage.and_then(|storage| storage.get_string(EDITOR_SETTINGS_KEY));
    EditorSettings::from_storage(text.as_deref())
}

/// Where egui's memory keeps the font size the app last wrote, so it is
/// only written when it changed.
fn font_size_id() -> egui::Id {
    egui::Id::unique("rred_font_size")
}

/// The request for the editor view without the keyboard: it draws the same
/// folds and find highlight, but carries none of the user's actions.
fn quiet_request(request: &EditorRequest) -> EditorRequest {
    EditorRequest {
        focus: false,
        key: None,
        goto: None,
        select: None,
        inactive_selection: None,
        reveal: None,
        highlight: request.highlight,
        auto_edit: None,
        editor_settings: request.editor_settings,
        match_brackets: request.match_brackets,
        hidden: request.hidden.clone(),
        foldable: request.foldable.clone(),
        diagnostics: request.diagnostics.clone(),
    }
}

/// Asks the user where to save `tab`, starting in its current folder.
/// `None` means the dialog was cancelled.
fn pick_save_path(tab: &DocumentTab) -> Option<PathBuf> {
    let dialog = rfd::FileDialog::new();
    let dialog = match tab.current_path.as_ref().and_then(|path| path.parent()) {
        Some(parent) => dialog.set_directory(parent),
        None => dialog,
    };
    dialog.save_file()
}

/// What the blame column shows for the active tab.
#[derive(Clone, Copy)]
pub struct BlameColumn<'a> {
    /// `None` while loading, or for a note instead (unsaved edits).
    pub blame: Option<&'a Blame>,
    /// Shown instead of the blame, when there is none to show.
    pub note: &'a str,
    pub now: i64,
}

impl TextEditorApp {
    /// Handles frame-level keyboard shortcuts and prioritized Escape dismissal.
    fn handle_frame_shortcuts_and_escape(&mut self, ctx: &egui::Context) {
        // While the Console has focus the shell gets every key, Escape
        // included, but the shortcuts that open or hide a terminal.
        let console_focused =
            self.show_console && ctx.memory(|m| m.has_focus(terminal::widget_id()));
        let shortcut = if console_focused {
            ctx.input_mut(|i| {
                [
                    (shortcuts::NEW_CONSOLE, ShortcutAction::NewConsole),
                    (shortcuts::TOGGLE_CONSOLE, ShortcutAction::ToggleConsole),
                ]
                .into_iter()
                .find(|(shortcut, _)| i.consume_shortcut(shortcut))
                .map(|(_, action)| action)
            })
        } else {
            ctx.input_mut(consume_shortcut)
        };
        if let Some(action) = shortcut {
            self.apply_shortcut(ctx, action);
        }

        // Centralized Escape precedence: never steal Escape from foreground
        // modals, popups, inline Explorer edits, or the Agent `@` picker.
        let modal_open = self.show_about_modal
            || self.pending_action.is_some()
            || self.active_tab().disk_conflict
            || self.git_confirm.is_some()
            || self.pending_delete.is_some()
            || self.lsp_rename.is_some()
            || self.lsp_actions.is_some();
        let foreground_overlay = modal_open
            || self.hunk_popup.is_some()
            || self.symbol_picker.visible
            || self.explorer.as_ref().is_some_and(|e| e.is_editing())
            || (self.show_agent && self.agent.picker_is_open())
            || self.git_graph.as_ref().is_some_and(|g| g.new_branch.is_some())
            || egui::Popup::is_any_open(ctx);

        // The palette floats over every bar, so its Escape comes first.
        if !modal_open
            && self.palette.visible
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.palette.close();
            self.editor_request.focus = true;
        } else if !console_focused && !foreground_overlay {
            if self.goto.visible
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.goto.visible = false;
                self.editor_request.focus = true;
            } else if self.find.visible
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.close_find();
            } else if self.search.visible
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.close_search();
            } else if self.diff_view.is_some()
                && !ctx.egui_wants_keyboard_input()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.close_diff_view();
            } else if self.git_graph.is_some()
                && !ctx.egui_wants_keyboard_input()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.toggle_git_graph(ctx);
            } else if self.zen_mode
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.toggle_zen_mode(ctx);
            }
        }
        if self.find.visible {
            self.refresh_find_matches();
        }
    }

    /// Top menu bar (with character count) and bottom status bar.
    fn show_top_and_status_bars(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Read before the menu bar: a click on it takes the editor's focus.
        let editor_had_focus = ctx.memory(|m| m.has_focus(self.editor_id()));

        if !self.zen_mode {
            let menu_bar = egui::Panel::top("top_panel").show(ui, |ui| {
                ui.horizontal(|ui| {
                    let [file, view, help] = ["menu.file", "menu.view", "menu.help"]
                        .map(|key| self.i18n.t(key).to_owned());

                    ui.menu_button(file, |ui| {
                        self.show_file_menu(ui, ctx);
                    });

                    let edit = self.i18n.t("menu.edit").to_owned();
                    ui.menu_button(edit, |ui| {
                        self.show_edit_menu(ui, ctx);
                    });

                    ui.menu_button(view, |ui| {
                        self.show_view_menu(ui);
                    });

                    ui.menu_button(help, |ui| {
                        self.show_help_menu(ui);
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let count = self.active_tab().text_content.chars().count().to_string();
                        ui.label(self.i18n.tf("toolbar.characters", &[("count", &count)]));
                    });
                });
            });
            self.note_menu_click(ctx, editor_had_focus, menu_bar.response.rect);

            egui::Panel::bottom("status_bar").show(ui, |ui| {
                self.show_status_bar(ui);
            });
        }
    }

    /// Modals and floating overlays rendered above the main workspace.
    fn show_modals_and_overlays(&mut self, ctx: &egui::Context) {
        about::show(ctx, &mut self.show_about_modal, &mut self.about, &self.i18n);
        self.show_settings_window(ctx);
        self.show_bookmarks_window(ctx);
        self.show_hunk_popup(ctx);
        self.show_lsp_rename_modal(ctx);
        self.show_lsp_actions_modal(ctx);

        #[allow(clippy::collapsible_if)]
        if self.pending_action.is_some() {
            let prompt_name = match self.pending_action {
                Some(PendingAction::CloseTab(idx)) => self
                    .tabs
                    .get(idx)
                    .map(|t| t.file_display_name(self.i18n.t("doc.untitled")))
                    .unwrap_or_else(|| self.file_display_name()),
                Some(PendingAction::Exit) => self
                    .tabs
                    .iter()
                    .find(|t| t.is_dirty())
                    .map(|t| t.file_display_name(self.i18n.t("doc.untitled")))
                    .unwrap_or_else(|| self.file_display_name()),
                _ => self.file_display_name(),
            };
            if let Some(response) = modals::show_unsaved_changes_modal(ctx, &prompt_name, &self.i18n) {
                self.handle_modal_response(ctx, response);
            }
        } else if self.active_tab().disk_conflict {
            let name = self.file_display_name();
            if let Some(choice) = modals::show_disk_conflict_modal(ctx, &name, &self.i18n) {
                self.resolve_disk_conflict(choice);
            }
        } else if self.git_confirm.is_some() {
            self.show_git_confirm(ctx);
        } else if self.pending_delete.is_some() {
            self.show_delete_confirm(ctx);
        }

        self.return_focus_after_menu(ctx);
    }
}

impl eframe::App for TextEditorApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string(UI_LANGUAGE_KEY, self.i18n.code().to_owned());
        storage.set_string(HISTORY_KEY, self.history.to_storage());
        storage.set_string(THEME_KEY, self.theme.slug().to_owned());
        storage.set_string(FONT_SIZE_KEY, zoom::to_storage(self.font_size));
        storage.set_string(AUTO_SAVE_KEY, self.auto_save.to_string());
        storage.set_string(EDITOR_SETTINGS_KEY, self.editor_settings.to_storage());
        storage.set_string(AGENT_SETTINGS_KEY, self.agent_settings.to_storage());
        storage.set_string(AGENT_PANEL_OPEN_KEY, self.show_agent.to_string());
        storage.set_string(SESSION_KEY, Session::from_app(self).to_storage());
    }

    fn on_exit(&mut self) {
        self.lsp.shutdown_all();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_close_request(&ctx);
        self.poll_agent(&ctx);
        self.poll_lsp(&ctx);
        self.poll_prettify(&ctx);
        let theme = theme::apply(&ctx, self.theme);
        self.highlighter.set_theme(theme.syntax);
        // `Ctrl` + scroll zooms the text. Taken before the editor is drawn,
        // so the new size is used in this very frame.
        self.zoom_with_wheel(&ctx);
        self.apply_font_size(ui);
        // The decorations the editor paints over the text, from View.
        editor_view::set_decorations(
            &ctx,
            editor_view::Decorations {
                indent_guides: self.show_indent_guides,
                whitespace: self.show_whitespace,
            },
        );
        self.autosave(&ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(self.window_title()));
        self.poll_disk(&ctx);
        // Files dropped on the window open in tabs, a folder as the
        // workspace. Read before git is polled, so the new folder's
        // repository is looked up in this very frame.
        let dropped = drop::paths(&ctx);
        if !dropped.is_empty() {
            self.open_dropped(dropped);
        }
        drop::show_hint(&ctx, &self.i18n);
        self.poll_git(&ctx);
        // A new repository replaces the graph: load it again, or close the
        // graph when there is no repository left.
        if self.git_graph.is_some() {
            if self.git.repo().is_some() {
                self.ensure_graph_loaded(&ctx, false);
            } else if !self.git.is_discovering() {
                self.toggle_git_graph(&ctx);
            }
        }

        self.handle_frame_shortcuts_and_escape(&ctx);
        self.show_top_and_status_bars(ui, &ctx);

        if self.search.visible {
            self.search.poll();
            // Go to Definition found one place: go there instead of listing it.
            if let Some(hit) = self.search.take_single() {
                self.close_search();
                self.open_search_hit(hit.path, hit.line);
            }
        }
        if self.search.visible && !self.zen_mode {
            let root = self.explorer.as_ref().map(|e| e.root().to_path_buf());
            let mut action = None;
            egui::Panel::bottom("find_in_files")
                .resizable(true)
                .default_size(180.0)
                .show(ui, |ui| {
                    action = search::show_panel(ui, &mut self.search, root.as_deref(), &self.i18n);
                });
            match (action, root) {
                (Some(SearchAction::Run), Some(root)) => self.search.start(&ctx, root),
                (Some(SearchAction::Open { path, line }), _) => self.open_search_hit(path, line),
                (Some(SearchAction::Close), _) => self.close_search(),
                _ => {}
            }
        }

        // 3. Activity Bar and Explorer sidebar. Both paint their own right
        // border, so egui's separator lines are turned off.
        let side_fill = theme::active(&ctx).sidebar.background;
        let side_frame = egui::Frame::NONE.fill(side_fill);
        let explorer_open =
            self.show_sidebar && self.sidebar_view == SidebarView::Explorer && self.explorer.is_some();
        let source_control_open =
            self.show_sidebar && self.sidebar_view == SidebarView::SourceControl;
        if !self.zen_mode {
            let activity = egui::Panel::left("activity_bar")
                .exact_size(activity_bar::WIDTH)
                .resizable(false)
                .show_separator_line(false)
                .frame(side_frame)
                .show(ui, |ui| {
                    let items = activity_bar::ActivityItems {
                        explorer_open,
                        search_open: self.search.visible,
                        source_control_open,
                        console_open: self.show_console,
                        explorer_tooltip: self.i18n.t("activity.explorer"),
                        search_tooltip: self.i18n.t("edit.find_in_files"),
                        source_control_tooltip: self.i18n.t("activity.source_control"),
                        console_tooltip: self.i18n.t("activity.console"),
                        agent_open: self.show_agent,
                        agent_tooltip: self.i18n.t("activity.agent"),
                        changes: self.git.change_count(),
                    };
                    activity_bar::show(ui, items)
                })
                .inner;
            if activity.explorer_clicked {
                self.toggle_explorer();
            }
            if activity.search_clicked {
                if self.search.visible {
                    self.close_search();
                } else {
                    self.open_search(&ctx);
                }
            }
            if activity.source_control_clicked {
                self.toggle_source_control();
            }
            if activity.console_clicked {
                self.toggle_console(&ctx);
            }
            if activity.agent_clicked {
                self.toggle_agent_panel(&ctx);
            }
        }

        let mut file_to_open = None;
        let mut file_history = None;
        let mut explorer_action = None;
        let mut find_in_files = false;
        let active_file = self.active_tab().current_path.clone();
        let mut scm_action = None;
        if self.show_sidebar && !self.zen_mode && self.sidebar_view == SidebarView::SourceControl {
            let folder = self.git_dir();
            egui::Panel::left("source_control_panel")
                .resizable(true)
                .default_size(240.0)
                .min_size(170.0)
                .max_size(500.0)
                .show_separator_line(false)
                .frame(side_frame)
                .show(ui, |ui| {
                    scm_action = source_control::show(
                        ui,
                        &mut self.git,
                        &mut self.scm,
                        folder.as_deref(),
                        &self.i18n,
                    );
                });
        }
        if let Some(action) = scm_action {
            self.apply_scm_action(&ctx, action);
        }
        #[allow(clippy::collapsible_if)]
        if self.show_sidebar && !self.zen_mode && self.sidebar_view == SidebarView::Explorer {
            if let Some(explorer) = self.explorer.as_mut() {
                egui::Panel::left("file_browser_panel")
                    .resizable(true)
                    .default_size(240.0)
                    .min_size(170.0)
                    .max_size(500.0)
                    .show_separator_line(false)
                    .frame(side_frame)
                    .show(ui, |ui| {
                        let tree =
                            file_browser::show(
                            ui,
                            explorer,
                            active_file.as_deref(),
                            Some(&self.git.decorations),
                            &self.i18n,
                        );
                        file_to_open = tree.open_file;
                        file_history = tree.file_history;
                        find_in_files = tree.find_in_files;
                        explorer_action = tree.action;
                    });
            }
        }

        if let Some(path) = file_to_open {
            self.trigger_open_specific_file(path);
        }
        if let Some(path) = file_history {
            self.open_file_history(&ctx, path);
        }
        if find_in_files {
            self.open_search(&ctx);
        }
        if let Some(action) = explorer_action {
            self.apply_explorer_action(action);
        }

        // Agent panel, full height on the right: declared before the
        // Console so the Console stays under the editor only.
        if self.show_agent && !self.zen_mode {
            self.show_agent_panel(ui);
        }
        // Console panel, below the editor and the Markdown preview: declared
        // after the side panels so it does not run under them.
        if self.show_console && !self.zen_mode {
            self.show_console_panel(ui);
        }
        if self.show_problems && !self.zen_mode {
            self.show_problems_panel(ui);
        }
        // Git Log panel, above the Console when both are shown.
        if self.show_git_log && !self.zen_mode && self.git_log.show(ui, &self.i18n) {
            self.show_git_log = false;
            self.editor_request.focus = true;
        }

        // A file's git diff, right of the editor, in place of the Markdown
        // preview.
        let mut diff_action = None;
        if !self.zen_mode
            && let Some(diff) = self.git.diff()
        {
            let half = ui.available_width() / 2.0;
            egui::Panel::right("git_diff")
                .resizable(true)
                .default_size(half)
                .min_size(200.0)
                .show(ui, |ui| {
                    diff_action = source_control::show_diff(ui, diff, &self.i18n);
                });
        }
        match diff_action {
            Some(DiffAction::Close) => self.git.close_diff(),
            Some(DiffAction::Restore { hash, path }) => {
                self.git_confirm = Some(GitConfirm::RestoreFile { hash, path });
            }
            Some(DiffAction::Goto(line)) => {
                let path = self.git.diff().map(|d| d.path.clone());
                if let Some(path) = path.filter(|p| self.active_tab().current_path.as_ref() != Some(p)) {
                    self.trigger_open_specific_file(path);
                }
                self.goto_line(line);
            }
            None => {}
        }

        // Markdown preview, right of the editor. Declared before the central
        // panel so the editor takes whatever width is left.
        let previewing = self.previewing();
        let mut preview_pos = None;
        let mut preview_jump = None;
        if previewing {
            let half = ui.available_width() / 2.0;
            egui::Panel::right("markdown_preview")
                .resizable(true)
                .default_size(half)
                .min_size(200.0)
                .show(ui, |ui| {
                    let text = &self.tabs[self.active_tab_index].text_content;
                    let scroll_to = self.scroll_sync.take_preview_offset();
                    let shown = self.markdown_preview.show(ui, text, &self.i18n, scroll_to);
                    preview_pos = Some(shown.pos);
                    preview_jump = shown.jumped_to_line;
                });
        }
        // The editor follows a jump to a heading in the preview.
        if let Some(line) = preview_jump {
            self.goto_line(line);
        }

        // 4. Central Panel (Main Text Editor Area)
        // No margin and the active tab's colour, so the active tab and the
        // editor below it read as one surface, as in VS Code.
        let editor_fill = theme::active(&ctx).tab.tab_active;
        let editor_frame = egui::Frame::NONE.fill(editor_fill);
        let mut graph_action = None;
        let mut diff_action = None;
        let mut welcome_action = None;
        egui::CentralPanel::default().frame(editor_frame).show(ui, |ui| {
            // The start page has no tabs to show; the Git Graph wins over it.
            if self.show_welcome && self.git_graph.is_none() {
                welcome_action = welcome::show(ui, &self.history, &self.i18n);
                self.scroll_sync.reset();
                return;
            }
            if !self.zen_mode {
                self.render_tab_bar(ui);
            }
            if let Some(mut graph) = self.git_graph.take() {
                graph_action = git_graph::show(ui, &mut graph, &mut self.git, &self.i18n);
                self.git_graph = Some(graph);
                self.scroll_sync.reset();
                return;
            }
            if self.diff_view.is_some() {
                diff_action = self.show_diff_view(ui);
                self.scroll_sync.reset();
                return;
            }

            if self.find.visible
                && let Some(action) = find::show_bar(ui, &mut self.find, &self.i18n)
            {
                self.apply_find_action(&ctx, action);
            }
            if self.goto.visible {
                let lines = find::line_count(&self.active_tab().text_content);
                match find::show_goto_bar(ui, &mut self.goto, lines, &self.i18n) {
                    Some(GotoAction::Go(line)) => self.goto_line(line),
                    Some(GotoAction::Close) => {
                        self.goto.visible = false;
                        self.editor_request.focus = true;
                    }
                    None => {}
                }
            }
            if self.symbol_picker.visible {
                match symbols::show_picker(ui, &mut self.symbol_picker, &self.i18n) {
                    Some(PickerAction::Go(line)) => {
                        self.symbol_picker.visible = false;
                        self.goto_line(line);
                    }
                    Some(PickerAction::Close) => {
                        self.symbol_picker.visible = false;
                        self.editor_request.focus = true;
                    }
                    None => {}
                }
            }
            let mut request = std::mem::take(&mut self.editor_request);
            request.highlight = self.find.visible.then_some(self.find.current).flatten();
            request.inactive_selection = (self.menu_focus == Some(self.editor_id()))
                .then(|| self.saved_selection(&ctx))
                .flatten();
            let (main_id, split_id) = (
                self.editor_id_of(Pane::Main),
                self.editor_id_of(Pane::Split),
            );
            let keyboard_pane = if self.split { self.focused_pane } else { Pane::Main };

            // `TextEdit::font` resolves this `TextStyle` the same way, so the
            // caret and selection line up with the highlighted glyphs.
            let font_id = egui::TextStyle::Monospace.resolve(ui.style());
            let too_large = text_content_exceeds_highlight_limit(&self.active_tab().text_content);

            let word_wrap = self.word_wrap;
            let line_numbers = self.show_line_numbers;
            let hint = self.i18n.t("editor.placeholder");
            let active_idx = self.active_tab_index;
            let language = self.tabs[active_idx].effective_language();
            request.auto_edit = Some(language);
            request.editor_settings = self.editor_settings;
            request.match_brackets = true;
            request.diagnostics = self.tabs[active_idx]
                .current_path
                .as_deref()
                .map_or_else(|| std::sync::Arc::from([]), |p| self.lsp.diagnostics_for(p));
            if !too_large {
                let tab = &mut self.tabs[active_idx];
                request.hidden = tab.hidden_ranges().to_vec();
                request.foldable = tab.foldable.clone();
            }

            // A tab the session restored opens at the caret and the offset
            // it was left at. Only on its first frame: egui keeps both from
            // then on, and the user's own request for this frame wins.
            let restored_view = if self.tabs[active_idx].restore_view
                && request.select.is_none()
                && request.goto.is_none()
            {
                self.tabs[active_idx].restore_view = false;
                Some((self.tabs[active_idx].caret, self.tabs[active_idx].scroll))
            } else {
                None
            };
            if let Some((caret, _)) = restored_view {
                request.select = Some((caret, caret));
            }

            let scroll_to = if previewing {
                self.scroll_sync.take_editor_offset()
            } else {
                restored_view.map(|(_, scroll)| scroll)
            };
            // Blame only speaks for the committed text: with unsaved edits
            // the lines would not line up, so a note takes its place.
            let blame_now = blame::now();
            let blame_loaded;
            let blame_column = if self.show_blame {
                let tab = &self.tabs[active_idx];
                match &tab.current_path {
                    Some(_) if tab.is_dirty() => Some(BlameColumn {
                        blame: None,
                        note: self.i18n.t("blame.save_first"),
                        now: blame_now,
                    }),
                    Some(path) if self.git.repo().is_some_and(|r| r.contains(path)) => {
                        let path = path.clone();
                        blame_loaded = self.git.blame(&ctx, &path).cloned();
                        Some(BlameColumn {
                            blame: blame_loaded.as_ref(),
                            note: self.i18n.t("blame.loading"),
                            now: blame_now,
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };
            let active_tab_id = self.tabs[active_idx].id;
            // The document, once; or twice side by side when the split is
            // on. Both views read the same tab, so an edit in either shows
            // in both; the typing goes to the view with the keyboard.
            let mut draw = |ui: &mut egui::Ui,
                            pane: Pane,
                            id: egui::Id,
                            request: EditorRequest,
                            scroll_to: Option<f32>| {
                let tab = &mut self.tabs[active_idx];
                let layout = match pane {
                    Pane::Main => &mut self.editor_layout,
                    Pane::Split => &mut self.editor_layout_split,
                };
                // Blame is one column at the left of the editor; the second
                // view leaves it out.
                let blame = if pane == Pane::Main { blame_column } else { None };
                if too_large {
                    render_editor_with(
                        ui,
                        &mut tab.text_content,
                        None,
                        word_wrap,
                        line_numbers,
                        hint,
                        Some(id),
                        request,
                        scroll_to,
                        &mut tab.bookmarks,
                        &tab.line_marks,
                        blame,
                        layout,
                    )
                } else {
                    let mut layouter = self
                        .highlighter
                        .layouter(language, font_id.clone())
                        .with_document_cache(&mut tab.highlight_cache);
                    render_editor_with(
                        ui,
                        &mut tab.text_content,
                        Some(&mut layouter),
                        word_wrap,
                        line_numbers,
                        hint,
                        Some(id),
                        request,
                        scroll_to,
                        &mut tab.bookmarks,
                        &tab.line_marks,
                        blame,
                        layout,
                    )
                }
            };
            let mut drawn: Vec<(Pane, (ScrollPos, egui::Response, FoldOutput))> =
                Vec::with_capacity(2);
            if self.split {
                let full = ui.available_rect_before_wrap();
                let half = ((full.width() - SPLIT_GAP) * 0.5).max(0.0);
                let left = egui::Rect::from_min_size(full.min, egui::vec2(half, full.height()));
                let right = egui::Rect::from_min_size(
                    egui::pos2(full.min.x + half + SPLIT_GAP, full.min.y),
                    egui::vec2((full.width() - half - SPLIT_GAP).max(0.0), full.height()),
                );
                // The seam between the two views.
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(left.right(), full.top()),
                        egui::vec2(SPLIT_GAP, full.height()),
                    ),
                    0.0,
                    theme::active(&ctx).tab.border,
                );
                for (pane, rect, id) in [
                    (Pane::Main, left, main_id),
                    (Pane::Split, right, split_id),
                ] {
                    let (pane_request, pane_scroll) = if pane == keyboard_pane {
                        (request.clone(), scroll_to)
                    } else {
                        (quiet_request(&request), None)
                    };
                    let painted = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .id_salt((pane, active_tab_id))
                                .max_rect(rect),
                            |ui| draw(ui, pane, id, pane_request, pane_scroll),
                        )
                        .inner;
                    drawn.push((pane, painted));
                }
            } else {
                let full = ui.available_rect_before_wrap();
                let painted = ui
                    .scope_builder(
                        egui::UiBuilder::new()
                            .id_salt((Pane::Main, active_tab_id))
                            .max_rect(full),
                        |ui| draw(ui, Pane::Main, main_id, request, scroll_to),
                    )
                    .inner;
                drawn.push((Pane::Main, painted));
            }
            // Which view holds the keyboard: the next frame's requests, the
            // status bar's caret and the menus act on it. When neither does
            // (a menu or a dialog has it), the view the app was acting on
            // keeps it, so the focus comes back to the right one.
            if self.split {
                let (main, side) = ctx.memory(|memory| {
                    (memory.has_focus(main_id), memory.has_focus(split_id))
                });
                if side {
                    self.focused_pane = Pane::Split;
                } else if main {
                    self.focused_pane = Pane::Main;
                }
            }
            let focused = if self.split { self.focused_pane } else { Pane::Main };
            // Where the caret and the view are, for the session: egui keeps
            // them in its memory, which does not outlive the process.
            let focused_id = if focused == Pane::Split { split_id } else { main_id };
            let tab = &mut self.tabs[active_idx];
            if let Some(caret) = egui::TextEdit::load_state(&ctx, focused_id)
                .and_then(|state| state.cursor.char_range())
                .map(|range| range.primary.index.0)
            {
                tab.caret = caret;
            }
            if let Some((pos, _, _)) = drawn.iter().find(|(pane, _)| *pane == focused).map(|(_, drawn)| drawn) {
                tab.scroll = pos.offset;
            }
            for (pane, (_, editor, folds)) in &drawn {
                // A caret a fold just hid moves out of it in the view the
                // typing goes to; the other view keeps the document folded.
                if let Some(line) = folds.reveal.filter(|_| *pane == focused) {
                    let tab = &mut self.tabs[active_idx];
                    tab.folds.reveal_line(&tab.text_content, line);
                }
                if let Some(header) = folds.toggle {
                    self.tabs[active_idx].folds.toggle(header);
                    self.keep_caret_visible(&ctx);
                }
                if let Some(line) = folds.clicked_change {
                    let pos = ctx
                        .input(|input| input.pointer.interact_pos())
                        .unwrap_or(editor.rect.left_top());
                    let popup = HunkPopup {
                        tab: active_idx,
                        line,
                        pos: pos + egui::vec2(8.0, 4.0),
                    };
                    // A second click on the same marker closes it.
                    self.hunk_popup = (self.hunk_popup.as_ref().map(|p| (p.tab, p.line))
                        != Some((active_idx, line)))
                    .then_some(popup);
                }
                self.show_editor_context_menu(&ctx, editor);
                if editor.changed() {
                    // The typing pauses from now.
                    self.note_edit(&ctx);
                }
                if editor.clicked() && ctx.input(|input| input.modifiers.command) {
                    self.goto_definition(&ctx, None);
                }
            }
            const HOVER_DWELL: std::time::Duration = std::time::Duration::from_millis(250);
            let hovered = drawn.iter().find_map(|(_, (_, _, folds))| folds.hovered_char);
            if let Some((char_idx, pointer)) = hovered {
                if let (Some(path), Some(root)) =
                    (self.tabs[active_idx].current_path.clone(), self.lsp_root())
                {
                    let now = Instant::now();
                    let same_target = self
                        .last_hover_target
                        .as_ref()
                        .is_some_and(|(p, c, _, _)| p == &path && *c == char_idx);
                    if !same_target {
                        self.last_hover_target = Some((path, char_idx, now, false));
                        self.lsp_hover_text = None;
                        self.pending_lsp_hover = None;
                        ctx.request_repaint_after(HOVER_DWELL);
                    } else if let Some((ref p, _, since, ref mut sent)) = self.last_hover_target
                        && !*sent
                    {
                        let elapsed = now.saturating_duration_since(since);
                        if elapsed >= HOVER_DWELL {
                            *sent = true;
                            let lang = self.tabs[active_idx].effective_language();
                            let (line, col) = crate::lsp::char_to_pos(
                                &self.tabs[active_idx].text_content,
                                char_idx,
                            );
                            let waker = Self::lsp_waker(&ctx);
                            if let Some(id) =
                                self.lsp.request_hover(p, lang, &root, line, col, &waker)
                            {
                                self.pending_lsp_hover = Some((id, pointer));
                            }
                        } else {
                            ctx.request_repaint_after(HOVER_DWELL - elapsed);
                        }
                    }
                }
            } else {
                self.last_hover_target = None;
                self.lsp_hover_text = None;
                self.pending_lsp_hover = None;
            }
            let diag_tooltip_shown = drawn.iter().any(|(_, (_, _, folds))| folds.showing_diag_tooltip);
            if !diag_tooltip_shown
                && let Some((_, ref text)) = self.lsp_hover_text
            {
                egui::Tooltip::always_open(
                    ctx.clone(),
                    ui.layer_id(),
                    egui::Id::unique("lsp_hover_tooltip"),
                    egui::PopupAnchor::Pointer,
                )
                .show(|ui| {
                    ui.set_max_width(480.0);
                    ui.label(text);
                });
            }
            match preview_pos {
                Some(preview_pos) => {
                    if let Some((pos, _, _)) =
                        drawn.iter().find(|(pane, _)| *pane == Pane::Main).map(|(_, drawn)| drawn)
                    {
                        self.scroll_sync.observe(*pos, preview_pos);
                    }
                }
                None => self.scroll_sync.reset(),
            }
        });
        self.show_palette(&ctx);
        match diff_action {
            Some(DiffViewAction::Close) => self.close_diff_view(),
            Some(DiffViewAction::Goto(line)) => self.goto_line(line),
            None => {}
        }
        if let Some(action) = graph_action {
            self.apply_graph_action(&ctx, action);
        }
        if let Some(action) = welcome_action {
            match action {
                WelcomeAction::NewFile => self.open_new_tab(),
                WelcomeAction::OpenFile => self.trigger_open_file(),
                WelcomeAction::OpenFolder => self.trigger_open_folder(),
                WelcomeAction::Open(entry) => self.open_recent(entry),
            }
        }

        self.show_modals_and_overlays(&ctx);

        // The status bar is drawn before the editor moves the caret and its
        // edits move the bookmarks; draw the frame again when it is stale.
        if !self.zen_mode
            && (self.caret_position(&ctx) != self.status_position
                || self.active_tab().bookmarks.len() != self.status_bookmarks)
        {
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// One frame rendering `body` with the given input events, discarding
    /// texture deltas. Returns the painted shapes.
    pub(crate) fn run_frame_with_events(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        mut body: impl FnMut(&mut egui::Ui),
    ) -> Vec<egui::epaint::ClippedShape> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| body(ui));
        output.textures_delta.clear();
        output.shapes
    }

    /// Moves the pointer to `pos` and clicks the primary button there.
    pub(crate) fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    /// Where the editor painted `text`, as `(galley rect, clip rect)` in screen
    /// coordinates, or `None` if it was not painted at all.
    pub(crate) fn painted_text(
        shapes: &[egui::epaint::ClippedShape],
        text: &str,
    ) -> Option<(egui::Rect, egui::Rect)> {
        shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == text => Some((
                egui::Rect::from_min_size(shape.pos, shape.galley.size()),
                clipped.clip_rect,
            )),
            _ => None,
        })
    }

    /// A fresh folder `rred_history_<name>` in the temp directory holding
    /// `a.txt` and `b.txt`.
    pub(crate) fn history_folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rred_history_{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::write(dir.join("b.txt"), "b").unwrap();
        dir
    }

    /// Where the gutter painted the number `n`, and in which colour.
    pub(crate) fn painted_number(
        shapes: &[egui::epaint::ClippedShape],
        n: usize,
    ) -> Option<(egui::Rect, egui::Color32)> {
        let label = n.to_string();
        shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == label => Some((
                egui::Rect::from_min_size(shape.pos, shape.galley.size()),
                shape.galley.job.sections[0].format.color,
            )),
            _ => None,
        })
    }

    /// Runs `poll_git` until `done` holds, for up to five seconds.
    pub(crate) fn poll_git_until(app: &mut TextEditorApp, ctx: &egui::Context, done: impl Fn(&TextEditorApp) -> bool) {
        for _ in 0..250 {
            app.poll_git(ctx);
            if done(app) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "git did not answer in time: repo {:?} missing {:?} status {:?} base {:?}",
            app.git.repo(),
            app.git.missing,
            app.git.status.as_ref().map(|s| (&s.head, &s.branch)),
            app.active_tab().git_base
        );
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;

    #[test]
    fn test_is_dirty_detection() {
        let mut app = TextEditorApp::default();
        assert!(!app.is_dirty());

        app.active_tab_mut().text_content = "Berubah".to_string();
        assert!(app.is_dirty());

        app.active_tab_mut().saved_content = "Berubah".to_string();
        assert!(!app.is_dirty());
    }

    #[test]
    fn test_window_title_formatting() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        assert_eq!(app.window_title(), "[Dokumen Baru] - Red Text Editor");

        app.active_tab_mut().text_content = "Teks baru".to_string();
        assert_eq!(app.window_title(), "[Dokumen Baru] * - Red Text Editor");

        app.active_tab_mut().current_path = Some(PathBuf::from("/home/user/document.txt"));
        app.active_tab_mut().saved_content = "Teks baru".to_string();
        assert_eq!(app.window_title(), "document.txt - Red Text Editor");

        app.active_tab_mut().text_content = "Teks diedit".to_string();
        assert_eq!(app.window_title(), "document.txt * - Red Text Editor");
    }

    /// A file over `MAX_OPEN_BYTES` is not read at all: the editor would
    /// freeze laying it out. The status bar says why.
    #[test]
    fn test_files_over_the_size_limit_are_not_opened() {
        let path = std::env::temp_dir().join("red_test_too_big.log");
        File::create(&path)
            .unwrap()
            .set_len(MAX_OPEN_BYTES + 1)
            .unwrap();
        let refused =
            |app: &TextEditorApp| Some((app.i18n.tf("msg.file_too_big", &[("limit", "10")]), true));

        // Into the untouched tab, and into a new tab beside an edited one.
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(path.clone());
        assert_eq!(app.active_tab().current_path, None);
        assert_eq!(app.status_message, refused(&app));

        app.active_tab_mut().text_content = "edited".into();
        app.status_message = None;
        app.open_file_in_tab(path.clone());
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.status_message, refused(&app));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_a_file_at_the_size_limit_opens() {
        let path = std::env::temp_dir().join("red_test_at_limit.log");
        File::create(&path)
            .unwrap()
            .set_len(MAX_OPEN_BYTES)
            .unwrap();
        let tab = DocumentTab::from_file(path.clone()).unwrap();
        assert_eq!(tab.text_content.len() as u64, MAX_OPEN_BYTES);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_load_file_and_save() {
        let temp_dir = std::env::temp_dir().join("rred_app_test");
        let _ = fs::create_dir_all(&temp_dir);
        let test_file = temp_dir.join("test_app_doc.txt");

        {
            let mut file = File::create(&test_file).unwrap();
            write!(file, "Hello from file").unwrap();
        }

        let mut app = TextEditorApp::default();
        app.load_file(test_file.clone());

        assert_eq!(app.active_tab().text_content, "Hello from file");
        assert_eq!(app.active_tab().saved_content, "Hello from file");
        assert_eq!(app.active_tab().current_path, Some(test_file.clone()));
        assert!(!app.is_dirty());
        assert_eq!(
            app.status_message,
            Some(("File berhasil dibuka.".to_string(), false))
        );

        app.active_tab_mut().text_content = "Modified content".to_string();
        assert!(app.is_dirty());

        let save_result = app.save();
        assert!(save_result);
        assert!(!app.is_dirty());
        assert_eq!(app.active_tab().saved_content, "Modified content");
        let reloaded = fs::read_to_string(&test_file).unwrap();
        assert_eq!(reloaded, "Modified content");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_trigger_open_specific_file_dirty_vs_clean() {
        let dir = std::env::temp_dir().join("rred_open_dirty_vs_clean_test");
        let _ = fs::create_dir_all(&dir);
        let clean_path = dir.join("clean.txt");
        let dirty_target = dir.join("dirty_target.txt");
        let _ = fs::write(&clean_path, "clean content");
        let _ = fs::write(&dirty_target, "target content");

        let mut app = TextEditorApp::default();

        // Clean: directly attempts to load
        app.trigger_open_specific_file(clean_path.clone());
        assert_eq!(app.pending_action, None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].text_content, "clean content");

        // Dirty: opening a file opens in a new tab without pending actions, keeping dirty tab intact
        app.active_tab_mut().text_content = "Modified".to_string();
        assert!(app.is_dirty());
        app.trigger_open_specific_file(dirty_target.clone());
        assert_eq!(app.pending_action, None);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);
        assert_eq!(app.tabs[0].text_content, "Modified");
        assert!(app.tabs[0].is_dirty());
        assert_eq!(app.tabs[1].text_content, "target content");
        assert!(!app.tabs[1].is_dirty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_effective_language_prefers_override() {
        let mut app = TextEditorApp::default();
        assert_eq!(
            app.active_tab().active_language,
            crate::highlighter::Language::PlainText
        );
        assert_eq!(app.active_tab().language_override, None);
        assert_eq!(
            app.effective_language(),
            crate::highlighter::Language::PlainText
        );

        app.active_tab_mut().active_language = crate::highlighter::Language::Rust;
        assert_eq!(app.effective_language(), crate::highlighter::Language::Rust);

        app.active_tab_mut().language_override = Some(crate::highlighter::Language::Php);
        assert_eq!(app.effective_language(), crate::highlighter::Language::Php);

        app.active_tab_mut().language_override = None;
        assert_eq!(app.effective_language(), crate::highlighter::Language::Rust);
    }

    #[test]
    fn test_load_file_updates_detected_language() {
        let dir = std::env::temp_dir().join("rred_app_lang_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.rs");
        std::fs::write(&path, "fn main() {}").unwrap();

        let mut app = TextEditorApp::default();
        app.load_file(path);
        assert_eq!(
            app.active_tab().active_language,
            crate::highlighter::Language::Rust
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_file_keeps_explicit_override() {
        let dir = std::env::temp_dir().join("rred_app_lang_override_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("script.php");
        std::fs::write(&path, "<?php echo 1;").unwrap();

        let mut app = TextEditorApp::default();
        app.active_tab_mut().language_override = Some(crate::highlighter::Language::Rust);
        app.load_file(path);
        assert_eq!(
            app.active_tab().active_language,
            crate::highlighter::Language::Php
        );
        assert_eq!(app.effective_language(), crate::highlighter::Language::Rust);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_default_starts_with_one_pristine_tab() {
        let app = TextEditorApp::default();
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab_index, 0);
        assert!(app.active_tab().is_pristine());
        assert!(!app.is_dirty());
        assert_eq!(app.file_display_name(), "[Dokumen Baru]");
    }

    #[test]
    fn test_open_new_tab() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab();
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);
        assert!(app.active_tab().is_pristine());
    }

    #[test]
    fn test_open_file_replaces_pristine_tab() {
        let temp_dir = std::env::temp_dir().join("rred_test_open_pristine");
        let _ = fs::create_dir_all(&temp_dir);
        let test_file = temp_dir.join("doc.txt");
        fs::write(&test_file, "hello world").unwrap();

        let mut app = TextEditorApp::default();
        assert_eq!(app.tabs.len(), 1);
        assert!(app.active_tab().is_pristine());

        app.open_file_in_tab(test_file.clone());
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab_index, 0);
        assert_eq!(app.active_tab().text_content, "hello world");
        assert_eq!(app.active_tab().current_path, Some(test_file));
        assert!(!app.active_tab().is_pristine());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_open_file_creates_new_tab_when_active_tab_is_not_pristine() {
        let temp_dir = std::env::temp_dir().join("rred_test_open_not_pristine");
        let _ = fs::create_dir_all(&temp_dir);
        let test_file = temp_dir.join("second.txt");
        fs::write(&test_file, "second file content").unwrap();

        let mut app = TextEditorApp::default();
        app.active_tab_mut().text_content = "user typed something".to_string();
        assert!(!app.active_tab().is_pristine());

        app.open_file_in_tab(test_file.clone());
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);
        assert_eq!(app.active_tab().text_content, "second file content");
        assert_eq!(app.active_tab().current_path, Some(test_file));
        assert_eq!(app.tabs[0].text_content, "user typed something");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_open_existing_file_focuses_tab_without_duplicate() {
        let temp_dir = std::env::temp_dir().join("rred_test_open_existing");
        let _ = fs::create_dir_all(&temp_dir);
        let file1 = temp_dir.join("file1.txt");
        let file2 = temp_dir.join("file2.txt");
        fs::write(&file1, "file 1").unwrap();
        fs::write(&file2, "file 2").unwrap();

        let mut app = TextEditorApp::default();
        app.open_file_in_tab(file1.clone());
        app.open_file_in_tab(file2);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);

        // Re-open file1: should not open a 3rd tab, but switch active_tab_index to 0
        app.open_file_in_tab(file1);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 0);
        assert_eq!(
            app.status_message,
            Some(("File sudah dibuka.".to_string(), false))
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_close_tab_adjusts_active_index() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab(); // tab 1
        app.open_new_tab(); // tab 2
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.active_tab_index, 2);

        // Close the active tab at the end (index 2) -> active index becomes 1
        app.close_tab(2);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);

        // Close tab 0 while active index is 1 -> active index shifts to 0
        app.close_tab(0);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab_index, 0);
    }

    fn app_with_tabs(dirty: &[bool]) -> TextEditorApp {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        for _ in 1..dirty.len() {
            app.open_new_tab();
        }
        for (i, d) in dirty.iter().enumerate() {
            app.tabs[i].current_path = Some(PathBuf::from(format!("t{i}.txt")));
            if *d {
                app.tabs[i].text_content = "edited".into();
            }
        }
        app
    }

    fn paths(app: &TextEditorApp) -> Vec<String> {
        app.tabs
            .iter()
            .map(|t| t.current_path.as_ref().unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn test_close_others_keeps_clicked_and_dirty_tabs() {
        let mut app = app_with_tabs(&[false, false, true, false]);
        app.active_tab_index = 3;
        app.close_tabs_where(1, |i, _| i != 1);
        assert_eq!(paths(&app), ["t1.txt", "t2.txt"]);
        assert_eq!(app.active_tab_index, 0, "active closed -> clicked tab (t1)");
    }

    #[test]
    fn test_close_to_right_keeps_active_when_it_survives() {
        let mut app = app_with_tabs(&[false, false, false, false]);
        app.active_tab_index = 0;
        app.close_tabs_where(1, |i, _| i > 1);
        assert_eq!(paths(&app), ["t0.txt", "t1.txt"]);
        assert_eq!(app.active_tab_index, 0);
    }

    #[test]
    fn test_close_saved_keeps_only_dirty_tabs() {
        let mut app = app_with_tabs(&[false, true, false, true]);
        app.active_tab_index = 2;
        app.close_tabs_where(2, |_, _| true);
        assert_eq!(paths(&app), ["t1.txt", "t3.txt"]);
        assert_eq!(app.active_tab_index, 1, "next survivor after active");
    }

    #[test]
    fn test_close_saved_with_all_saved_leaves_blank_tab() {
        let mut app = app_with_tabs(&[false, false]);
        app.close_tabs_where(0, |_, _| true);
        assert_eq!(app.tabs.len(), 1);
        assert!(app.active_tab().is_pristine());
    }

    #[test]
    fn test_line_shortcuts_edit_the_document_and_reselect() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "one\ntwo".to_owned();
        // No caret placed yet: the start of the document.
        app.apply_shortcut(&ctx, ShortcutAction::MoveLineDown);
        assert_eq!(app.active_tab().text_content, "two\none");
        assert_eq!(app.editor_request.select, Some((4, 4)));
        assert!(app.editor_request.focus);
        app.apply_shortcut(&ctx, ShortcutAction::CopyLineDown);
        assert_eq!(app.active_tab().text_content, "two\ntwo\none");
        app.apply_shortcut(&ctx, ShortcutAction::DeleteLine);
        assert_eq!(app.active_tab().text_content, "two\none");
        app.apply_shortcut(&ctx, ShortcutAction::SelectNextMatch);
        assert_eq!(app.editor_request.select, Some((0, 3)));
        // Ignored on the start page.
        app.show_welcome = true;
        app.apply_shortcut(&ctx, ShortcutAction::DeleteLine);
        assert_eq!(app.active_tab().text_content, "two\none");
    }

    #[test]
    fn test_fold_commands_change_the_folds() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        // Blocks: (0, 3), (1, 2), (4, 5).
        app.active_tab_mut().text_content = String::from("a\n  b\n    c\n  d\ne\n  f\n");
        let put_caret = |app: &TextEditorApp, at| {
            let mut state = egui::TextEdit::load_state(&ctx, app.editor_id()).unwrap_or_default();
            let caret = egui::text::CCursorRange::one(egui::text::CCursor::new(at));
            state.cursor.set_char_range(Some(caret));
            state.store(&ctx, app.editor_id());
        };
        let folded = |app: &TextEditorApp| -> Vec<usize> {
            (0..6).filter(|&h| app.active_tab().folds.is_folded(h)).collect()
        };
        // On "    c": its innermost block is "  b"'s, which hides the caret,
        // so the caret moves to the end of the header.
        put_caret(&app, 8);
        app.apply_shortcut(&ctx, ShortcutAction::Fold);
        assert_eq!(folded(&app), vec![1]);
        assert_eq!(app.editor_request.select, Some((5, 5)));
        put_caret(&app, 5);
        // Folding again folds the next block out.
        app.apply_shortcut(&ctx, ShortcutAction::Fold);
        assert_eq!(folded(&app), vec![0, 1]);
        put_caret(&app, 1);
        app.apply_shortcut(&ctx, ShortcutAction::Unfold);
        assert_eq!(folded(&app), vec![1]);
        app.apply_shortcut(&ctx, ShortcutAction::UnfoldAll);
        assert!(folded(&app).is_empty());
        app.apply_shortcut(&ctx, ShortcutAction::FoldAll);
        assert_eq!(folded(&app), vec![0, 1, 4]);
    }

    #[test]
    fn test_go_to_line_into_a_folded_block_unfolds_it() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = String::from("a {\n  b\n  c\n}\n");
        app.active_tab_mut().folds.fold(0);
        let frame = |app: &mut TextEditorApp| {
            run_frame_with_events(&ctx, Vec::new(), |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            });
        };
        frame(&mut app);
        assert!(app.active_tab().folds.is_folded(0), "a frame keeps the fold");
        app.goto_line(2);
        frame(&mut app);
        assert!(app.active_tab().folds.is_empty());
    }

    #[test]
    fn test_typing_on_a_folded_header_keeps_the_fold() {
        let mut tab = DocumentTab::default_new();
        tab.text_content = String::from("a {\n  b\n}\n");
        tab.folds.fold(0);
        assert_eq!(tab.hidden_ranges(), &[(3, 7)]);
        tab.text_content.insert(0, 'x');
        assert_eq!(tab.hidden_ranges(), &[(4, 8)]);
        assert!(tab.folds.is_folded(0));
        // Typing inside the hidden lines unfolds them.
        tab.text_content.insert(6, 'z');
        assert!(tab.hidden_ranges().is_empty());
    }

    #[test]
    fn test_go_to_bracket_moves_the_caret_to_the_partner() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = String::from("f(a[1]) + x");
        let put_caret = |app: &TextEditorApp, at| {
            let mut state = egui::TextEdit::load_state(&ctx, app.editor_id()).unwrap_or_default();
            let caret = egui::text::CCursorRange::one(egui::text::CCursor::new(at));
            state.cursor.set_char_range(Some(caret));
            state.store(&ctx, app.editor_id());
        };
        // Before "(": lands after ")".
        put_caret(&app, 1);
        app.apply_shortcut(&ctx, ShortcutAction::GoToBracket);
        assert_eq!(app.editor_request.select, Some((7, 7)));
        assert_eq!(app.editor_request.reveal, Some((7, 7)));
        assert!(app.editor_request.focus);
        // And back.
        app.editor_request = EditorRequest::default();
        put_caret(&app, 7);
        app.apply_shortcut(&ctx, ShortcutAction::GoToBracket);
        assert_eq!(app.editor_request.select, Some((1, 1)));
        // No bracket at the caret: nothing moves.
        app.editor_request = EditorRequest::default();
        put_caret(&app, 9);
        app.apply_shortcut(&ctx, ShortcutAction::GoToBracket);
        assert_eq!(app.editor_request.select, None);
    }

    #[test]
    fn test_toggle_comment_follows_the_language_or_reports_none() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "let x = 1;".to_owned();
        app.active_tab_mut().language_override = Some(Language::Rust);
        app.apply_shortcut(&ctx, ShortcutAction::ToggleComment);
        assert_eq!(app.active_tab().text_content, "// let x = 1;");
        app.apply_shortcut(&ctx, ShortcutAction::ToggleComment);
        assert_eq!(app.active_tab().text_content, "let x = 1;");
        app.active_tab_mut().language_override = Some(Language::PlainText);
        app.apply_shortcut(&ctx, ShortcutAction::ToggleComment);
        assert_eq!(app.active_tab().text_content, "let x = 1;");
        assert!(app.status_message.as_ref().is_some_and(|(_, error)| *error));
    }

    #[test]
    fn test_tab_shortcuts_wrap_around() {
        let ctx = egui::Context::default();
        let mut app = app_with_tabs(&[false, false, false]);
        app.active_tab_index = 2;
        app.apply_shortcut(&ctx, ShortcutAction::NextTab);
        assert_eq!(app.active_tab_index, 0);
        app.apply_shortcut(&ctx, ShortcutAction::PrevTab);
        assert_eq!(app.active_tab_index, 2);
        app.apply_shortcut(&ctx, ShortcutAction::NewTab);
        assert_eq!(app.tabs.len(), 4);
    }

    #[test]
    fn test_zen_mode_toggles_with_shortcut() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        assert!(!app.zen_mode);
        app.apply_shortcut(&ctx, ShortcutAction::ZenMode);
        assert!(app.zen_mode && app.editor_request.focus);
        app.apply_shortcut(&ctx, ShortcutAction::ZenMode);
        assert!(!app.zen_mode);
    }

    #[test]
    fn test_open_settings_toggles_the_window() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        assert!(!app.show_settings);
        app.apply_shortcut(&ctx, ShortcutAction::OpenSettings);
        assert!(app.show_settings);
        app.apply_shortcut(&ctx, ShortcutAction::OpenSettings);
        assert!(!app.show_settings);
    }

    #[test]
    fn test_welcome_shows_at_start_and_after_the_last_tab_closes() {
        let mut app = TextEditorApp::default();
        assert!(app.show_welcome, "the start page opens the editor");
        assert_eq!(app.window_title(), "Red Text Editor");
        app.open_file_in_tab(PathBuf::from("/nonexistent/x.txt"));
        assert!(app.show_welcome, "a failed open keeps the page");
        app.open_new_tab();
        assert!(!app.show_welcome, "a new file dismisses it");
        assert_eq!(app.tabs.len(), 1, "New File takes the blank tab underneath");
        app.open_new_tab();
        app.close_tab(app.active_tab_index);
        assert!(!app.show_welcome, "one tab still open");
        app.goto.visible = true;
        app.close_tab(0);
        assert!(app.show_welcome, "the last tab closed");
        assert!(!app.goto.visible, "the page closes the editor's bars");
        app.open_file_in_tab(PathBuf::from("Cargo.toml"));
        assert!(!app.show_welcome, "opening a file dismisses it");
        app.close_tabs_where(app.active_tab_index, |_, _| true);
        assert!(app.show_welcome, "closing every tab brings it back");
    }

    #[test]
    fn test_editor_shortcuts_are_ignored_on_the_welcome_page() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        app.apply_shortcut(&ctx, ShortcutAction::Find);
        assert!(!app.find.visible);
        app.open_new_tab();
        app.apply_shortcut(&ctx, ShortcutAction::Find);
        assert!(app.find.visible);
    }

    #[test]
    fn test_no_markdown_preview_on_the_welcome_page() {
        let mut app = markdown_app();
        app.show_markdown_preview = true;
        app.show_welcome = true;
        assert!(!app.previewing());
    }

    #[test]
    fn test_editor_shortcuts_are_ignored_while_the_graph_is_open() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        let Some(repo) = crate::git::temp_repo("app_graph_keys") else { return };
        let root = repo.root().to_path_buf();
        app.git.open(&ctx, root.clone());
        for _ in 0..250 {
            app.git.poll(&ctx);
            if app.git.repo().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        app.apply_shortcut(&ctx, ShortcutAction::GitGraph);
        assert!(app.git_graph.is_some());
        app.apply_shortcut(&ctx, ShortcutAction::Find);
        assert!(!app.find.visible, "Find waits for the editor");
        app.apply_shortcut(&ctx, ShortcutAction::GitGraph);
        app.apply_shortcut(&ctx, ShortcutAction::Find);
        assert!(app.find.visible);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_goto_line_moves_caret_and_scrolls() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "ab\ncde\nf".into();
        app.apply_shortcut(&egui::Context::default(), ShortcutAction::GotoLine);
        assert!(app.goto.visible && app.goto.focus);
        app.goto_line(2);
        assert!(!app.goto.visible);
        assert_eq!(app.editor_request.goto, Some(3));
        assert_eq!(app.editor_request.reveal, Some((3, 3)));
        assert!(app.editor_request.focus);
    }

    #[test]
    fn test_goto_line_places_the_caret() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique(("editor", 0));
        let mut text = "ab\ncde\nf".to_owned();
        let mut frame = |request: EditorRequest| {
            let mut request = Some(request);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                super::render_editor_with(
                    ui,
                    &mut text,
                    None,
                    false,
                    false,
                    "",
                    Some(id),
                    request.take().unwrap(),
                    None,
                    &mut Bookmarks::default(),
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
            });
            out.textures_delta.clear();
        };
        frame(EditorRequest { focus: true, goto: Some(3), ..Default::default() });
        frame(EditorRequest::default());
        let range = egui::TextEdit::load_state(&ctx, id).unwrap().cursor.char_range().unwrap();
        assert_eq!(range.primary.index.0, 3);
    }

    #[test]
    fn test_find_in_files_shortcut_and_hit_navigation() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir().join(format!("red_fif_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.txt");
        fs::write(&file, "l1\nl2\nl3\n").unwrap();

        let mut app = TextEditorApp::default();
        app.apply_shortcut(&ctx, ShortcutAction::FindInFiles);
        assert!(app.search.visible && app.search.focus_query);
        app.open_search_hit(file.clone(), 3);
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&file));
        assert_eq!(app.editor_request.goto, Some(6), "caret at the start of line 3");
        app.close_search();
        assert!(!app.search.visible && app.search.hits.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_next_walks_matches_and_wraps() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        app.active_tab_mut().text_content = "ab ab ab".into();
        app.find.query = "ab".into();
        app.find_step(&ctx, FindAction::Next);
        assert_eq!(app.find.current, Some((0, 2)));
        app.find_step(&ctx, FindAction::Next);
        assert_eq!(app.find.current, Some((3, 5)));
        app.find_step(&ctx, FindAction::Next);
        app.find_step(&ctx, FindAction::Next);
        assert_eq!(app.find.current, Some((0, 2)), "wraps");
        app.find_step(&ctx, FindAction::Prev);
        assert_eq!(app.find.current, Some((6, 8)), "wraps backwards");
        assert_eq!(app.editor_request.reveal, Some((6, 8)));
    }

    #[test]
    fn test_replace_current_then_replace_all() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        app.active_tab_mut().text_content = "cat cat cat".into();
        app.find.query = "cat".into();
        app.find.replacement = "dog".into();
        app.find_step(&ctx, FindAction::Next);
        app.replace_current(&ctx);
        assert_eq!(app.active_tab().text_content, "dog cat cat");
        assert_eq!(app.find.current, Some((4, 7)), "moves on to the next match");
        app.replace_all();
        assert_eq!(app.active_tab().text_content, "dog dog dog");
        assert!(app.status_message.is_some());
    }

    #[test]
    fn test_find_shortcuts_open_and_close_the_bar() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.apply_shortcut(&ctx, ShortcutAction::Find);
        assert!(app.find.visible && !app.find.replace_mode && app.find.focus_query);
        app.apply_shortcut(&ctx, ShortcutAction::Replace);
        assert!(app.find.replace_mode);
        app.close_find();
        assert!(!app.find.visible && app.find.matches.is_empty());
    }

    /// The menu's Undo presses Ctrl+Z in the editor, which must work even
    /// though the click on the menu took focus away.
    #[test]
    fn test_menu_undo_reverts_typing() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique(("editor", 0));
        let text = std::cell::RefCell::new(String::new());
        let frame = |time: f64, events: Vec<egui::Event>, request: EditorRequest| {
            let mut request = Some(request);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                super::render_editor_with(
                    ui,
                    &mut text.borrow_mut(),
                    None,
                    false,
                    false,
                    "",
                    Some(id),
                    request.take().unwrap(),
                    None,
                    &mut Bookmarks::default(),
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
            });
            out.textures_delta.clear();
        };
        let focus = || EditorRequest { focus: true, ..Default::default() };
        frame(0.0, Vec::new(), focus());
        frame(0.1, Vec::new(), focus());
        frame(0.2, vec![egui::Event::Text("hello".into())], EditorRequest::default());
        frame(2.0, Vec::new(), EditorRequest::default());
        assert_eq!(*text.borrow(), "hello");
        frame(3.0, Vec::new(), EditorRequest { focus: true, key: Some(egui::Key::Z), ..Default::default() });
        frame(3.1, Vec::new(), EditorRequest::default());
        assert_eq!(*text.borrow(), "", "undo reverts the typed text");
    }

    /// A click on a menu takes the focus, and egui then keeps only the caret
    /// in the editor's state. The editor remembers the selection, and a
    /// `select` request puts it back once the menu closes.
    #[test]
    fn test_selection_survives_focus_lost_to_a_menu() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique(("editor", 0));
        let mut text = "hello world".to_owned();
        let mut frame = |request: EditorRequest| {
            let mut request = Some(request);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                super::render_editor_with(
                    ui,
                    &mut text,
                    None,
                    false,
                    false,
                    "",
                    Some(id),
                    request.take().unwrap(),
                    None,
                    &mut Bookmarks::default(),
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
            });
            out.textures_delta.clear();
        };
        let selection = |ctx: &egui::Context| {
            let range = egui::TextEdit::load_state(ctx, id)?.cursor.char_range()?;
            let (a, b) = (range.primary.index.0, range.secondary.index.0);
            Some((a.min(b), a.max(b)))
        };

        frame(EditorRequest { focus: true, select: Some((0, 5)), ..Default::default() });
        frame(EditorRequest::default());
        assert_eq!(selection(&ctx), Some((0, 5)));

        ctx.memory_mut(|m| m.surrender_focus(id));
        frame(EditorRequest { inactive_selection: Some((0, 5)), ..Default::default() });
        let (a, b) = selection(&ctx).unwrap();
        assert_eq!(a, b, "egui keeps only the caret once the focus is gone");
        let saved = ctx.data(|d| d.get_temp::<find::Range>(id.with("saved_selection")));
        assert_eq!(saved, Some((0, 5)), "the editor remembers the selection");

        frame(EditorRequest { focus: true, select: saved, ..Default::default() });
        assert_eq!(selection(&ctx), Some((0, 5)), "the selection is back");
    }

    /// Right-clicks `char` index `at` of "hello world", selected `(0, 5)`,
    /// and returns the selection afterwards and whether the menu opened.
    fn right_click_selected_editor(at: f32) -> (find::Range, bool) {
        let ctx = egui::Context::default();
        let id = egui::Id::unique(("editor", 0));
        let mut text = "hello world".to_owned();
        let mut frame = |events: Vec<egui::Event>, request: EditorRequest| {
            let mut request = Some(request);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut editor = None;
            let mut out = ctx.run_ui(input, |ui| {
                let (_, response, _) = super::render_editor_with(
                    ui,
                    &mut text,
                    None,
                    false,
                    false,
                    "",
                    Some(id),
                    request.take().unwrap(),
                    None,
                    &mut Bookmarks::default(),
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
                response.context_menu(|ui| {
                    ui.label("menu");
                });
                editor = Some(response);
            });
            out.textures_delta.clear();
            editor.unwrap()
        };
        let editor = frame(Vec::new(), EditorRequest { focus: true, select: Some((0, 5)), ..Default::default() });
        frame(Vec::new(), EditorRequest::default());

        let font_id = egui::TextStyle::Monospace.resolve(&ctx.global_style());
        let char_width = ctx.fonts_mut(|f| f.glyph_width(&font_id, 'a'));
        // The editor's inner margin is 8 points left and 6 on top.
        let pos = editor.rect.min + egui::vec2(8.0 + at * char_width, 10.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(pos), button(true)], EditorRequest::default());
        let editor = frame(vec![button(false)], EditorRequest::default());
        assert!(editor.secondary_clicked());

        let range = egui::TextEdit::load_state(&ctx, id).unwrap().cursor.char_range().unwrap();
        let (a, b) = (range.primary.index.0, range.secondary.index.0);
        ((a.min(b), a.max(b)), egui::Popup::is_any_open(&ctx))
    }

    #[test]
    fn test_right_click_inside_the_selection_keeps_it() {
        assert_eq!(right_click_selected_editor(2.5), ((0, 5), true));
    }

    #[test]
    fn test_right_click_outside_the_selection_moves_the_caret() {
        assert_eq!(right_click_selected_editor(8.0), ((8, 8), true));
    }

    /// An app whose editor lost `range` of "hello world" to a menu click.
    fn app_with_menu_selection(ctx: &egui::Context, range: find::Range) -> TextEditorApp {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "hello world".into();
        app.menu_focus = Some(app.editor_id());
        ctx.data_mut(|d| d.insert_temp(app.saved_selection_id(), range));
        app
    }

    #[test]
    fn test_menu_copy_and_cut_use_the_remembered_selection() {
        let ctx = egui::Context::default();
        let mut app = app_with_menu_selection(&ctx, (6, 11));
        assert_eq!(app.selected_text(&ctx).map(|(_, t)| t).as_deref(), Some("world"));

        app.cut_selection(&ctx);
        assert_eq!(app.active_tab().text_content, "hello ");
        assert_eq!(app.editor_request.goto, Some(6));
        assert_eq!(app.selected_text(&ctx), None, "cut drops the selection");
    }

    #[test]
    fn test_remembered_selection_is_ignored_without_a_menu() {
        let ctx = egui::Context::default();
        let mut app = app_with_menu_selection(&ctx, (6, 11));
        app.menu_focus = None;
        assert_eq!(app.selected_text(&ctx), None);
    }

    #[test]
    fn test_closing_a_menu_returns_focus_and_selection() {
        let ctx = egui::Context::default();
        let mut app = app_with_menu_selection(&ctx, (0, 5));
        app.return_focus_after_menu(&ctx);
        assert_eq!(app.menu_focus, None);
        assert!(app.editor_request.focus);
        assert_eq!(app.editor_request.select, Some((0, 5)));
    }

    #[test]
    fn test_menu_focus_is_not_returned_under_a_dialog_or_to_another_tab() {
        let ctx = egui::Context::default();
        let mut app = app_with_menu_selection(&ctx, (0, 5));
        app.show_about_modal = true;
        app.return_focus_after_menu(&ctx);
        assert!(!app.editor_request.focus);
        assert_eq!(app.editor_request.select, None);

        let mut app = app_with_menu_selection(&ctx, (0, 5));
        app.open_new_tab();
        app.return_focus_after_menu(&ctx);
        assert_eq!(app.menu_focus, None);
        assert_eq!(app.editor_request.select, None);
    }

    #[test]
    fn test_close_last_tab_creates_new_blank_tab() {
        let mut app = TextEditorApp::default();
        app.active_tab_mut().text_content = "some edited text".to_string();
        app.active_tab_mut().current_path = Some(PathBuf::from("test.txt"));
        assert!(!app.active_tab().is_pristine());

        app.close_tab(0);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab_index, 0);
        assert!(app.active_tab().is_pristine());
        assert!(app.active_tab().text_content.is_empty());
        assert_eq!(app.active_tab().current_path, None);
    }

    #[test]
    fn test_dirty_tab_triggers_close_tab_pending_action() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab();
        app.active_tab_mut().text_content = "dirty content".to_string();
        assert!(app.active_tab().is_dirty());

        app.trigger_close_tab(1);
        assert_eq!(app.pending_action, Some(PendingAction::CloseTab(1)));
        assert_eq!(app.tabs.len(), 2); // Tab was not closed yet

        // If clean, closes immediately
        app.active_tab_mut().saved_content = "dirty content".to_string();
        assert!(!app.active_tab().is_dirty());
        app.pending_action = None;
        app.trigger_close_tab(1);
        assert_eq!(app.pending_action, None);
        assert_eq!(app.tabs.len(), 1);
    }

    /// A tab's own line cache is filled by the editor and survives edits and
    /// other tabs, so only touched lines are re-parsed.
    #[test]
    fn test_tab_maintains_incremental_highlight_cache() {
        let ctx = egui::Context::default();
        let mut highlighter = SyntaxHighlighter::new();
        let mut tab_a = DocumentTab::default_new();
        let mut tab_b = DocumentTab::default_new();
        tab_a.text_content = "fn one() {}\nfn two() {}".to_string();
        tab_b.text_content = "fn other() {}".to_string();

        let mut frame = |tab: &mut DocumentTab| {
            run_frame_with_events(&ctx, Vec::new(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
                    let mut layouter = highlighter
                        .layouter(Language::Rust, font_id)
                        .with_document_cache(&mut tab.highlight_cache);
                    super::render_editor(ui, &mut tab.text_content, Some(&mut layouter), false, false, "");
                });
            });
        };
        frame(&mut tab_a);
        frame(&mut tab_b);
        assert_eq!(tab_a.highlight_cache.lines.len(), 2);
        assert_eq!(tab_b.highlight_cache.lines.len(), 1);

        tab_a.text_content = "fn one() {}\nfn two_edited() {}".to_string();
        frame(&mut tab_a);
        assert_eq!(tab_a.highlight_cache.lines[1].text, "fn two_edited() {}");
        assert_eq!(tab_b.highlight_cache.lines[0].text, "fn other() {}");
    }

    /// A frame of the app lays the active tab out through the editor's
    /// cache. There is one for all tabs: a galley takes tens of bytes per
    /// character, too much to keep for tabs that are not shown.
    #[test]
    fn test_frame_lays_out_the_active_tab_through_the_editor_cache() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        app.active_tab_mut().text_content = "fn main() {}\n".to_string();
        app.open_new_tab();
        app.active_tab_mut().text_content = "second\n".to_string();
        let frame = |app: &mut TextEditorApp| {
            run_frame_with_events(&ctx, Vec::new(), |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            });
            app.editor_layout.last_galley().map(|g| g.text().to_owned())
        };
        assert_eq!(frame(&mut app).as_deref(), Some("second\n"));
        app.active_tab_index = 0;
        assert_eq!(frame(&mut app).as_deref(), Some("fn main() {}\n"));
    }

    #[test]
    fn test_word_wrap_defaults_to_off() {
        assert!(!TextEditorApp::default().word_wrap);
    }

    /// A fresh folder `rred_app_<name>` in the temp directory holding
    /// `notes.txt`.
    fn folder_with_notes(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rred_app_{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.txt"), "notes").unwrap();
        dir
    }

    /// File → New File… opens the Explorer's name field in the active
    /// file's folder, or in the workspace root when the active tab has no
    /// file inside it; without a workspace it does nothing.
    #[test]
    fn test_new_file_from_the_menu_starts_in_the_active_folder() {
        use crate::file_browser::EditTarget;
        let dir = folder_with_notes("menu_new_file");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        let parent = |app: &TextEditorApp| {
            app.explorer.as_ref().and_then(|e| e.editing()).map(|edit| edit.target.clone())
        };

        let mut app = TextEditorApp::default();
        assert!(!app.new_file_in_active_folder(), "no workspace, nothing to do");

        app.open_folder(dir.clone());
        app.show_sidebar = false;
        assert!(app.new_file_in_active_folder());
        assert_eq!(parent(&app), Some(EditTarget::NewFile { parent: dir.clone() }));
        assert!(app.show_sidebar && app.sidebar_view == SidebarView::Explorer);

        app.open_file_in_tab(dir.join("src/main.rs"));
        assert!(app.new_file_in_active_folder());
        assert_eq!(parent(&app), Some(EditTarget::NewFile { parent: dir.join("src") }));

        let outside = std::env::temp_dir().join("rred_app_menu_new_file_outside.txt");
        fs::write(&outside, "x").unwrap();
        app.open_file_in_tab(outside.clone());
        assert_eq!(app.active_tab().current_path.as_deref(), Some(outside.as_path()));
        app.new_file_in_active_folder();
        assert_eq!(parent(&app), Some(EditTarget::NewFile { parent: dir.clone() }));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn test_new_file_without_workspace_creates_and_opens_picked_file() {
        let dir = folder_with_notes("new_file_no_ws");
        let target = dir.join("created.txt");
        let mut app = TextEditorApp::default();

        assert!(!app.new_file_with(|_| None));
        assert!(app.show_welcome);

        assert!(app.new_file_with(|_| Some(target.clone())));
        assert!(target.is_file());
        assert!(!app.show_welcome);
        assert_eq!(
            app.active_tab().current_path.as_deref(),
            Some(target.as_path())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_create_file_action_opens_the_new_file() {
        let dir = folder_with_notes("explorer_create");
        let mut app = TextEditorApp {
            explorer: Some(Explorer::new(dir.clone())),
            ..TextEditorApp::default()
        };
        app.apply_explorer_action(ExplorerAction::Create {
            dir: dir.clone(),
            name: "added.rs".into(),
            folder: false,
        });
        assert!(dir.join("added.rs").is_file());
        assert_eq!(app.active_tab().current_path.as_deref(), Some(dir.join("added.rs").as_path()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rename_action_moves_the_tab_and_its_language() {
        let dir = folder_with_notes("explorer_rename");
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(dir.join("notes.txt"));
        app.active_tab_mut().text_content.push_str(" edited");

        app.apply_explorer_action(ExplorerAction::Rename {
            from: dir.join("notes.txt"),
            name: "notes.rs".into(),
        });
        let tab = app.active_tab();
        assert_eq!(tab.current_path.as_deref(), Some(dir.join("notes.rs").as_path()));
        assert_eq!(tab.active_language, Language::Rust);
        assert_eq!(tab.text_content, "notes edited", "unsaved edits stay");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_renaming_a_folder_moves_every_tab_under_it() {
        let dir = folder_with_notes("explorer_rename_dir");
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "a").unwrap();
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(dir.join("src/a.rs"));
        app.open_file_in_tab(dir.join("notes.txt"));

        app.apply_explorer_action(ExplorerAction::Rename { from: dir.join("src"), name: "lib".into() });
        let paths: Vec<_> = app.tabs.iter().filter_map(|t| t.current_path.clone()).collect();
        assert_eq!(paths, vec![dir.join("lib/a.rs"), dir.join("notes.txt")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_close_tabs_under_keeps_unsaved_tabs() {
        let dir = folder_with_notes("explorer_delete_tabs");
        fs::write(dir.join("other.txt"), "other").unwrap();
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(dir.join("notes.txt"));
        app.open_file_in_tab(dir.join("other.txt"));
        app.active_tab_mut().text_content.push_str(" edited");

        app.close_tabs_under(&dir);
        let paths: Vec<_> = app.tabs.iter().filter_map(|t| t.current_path.clone()).collect();
        assert_eq!(paths, vec![dir.join("other.txt")], "the clean tab closes, the dirty one stays");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_delete_action_waits_for_confirmation() {
        let dir = folder_with_notes("explorer_delete_ask");
        let mut app = TextEditorApp::default();
        app.apply_explorer_action(ExplorerAction::Delete(dir.join("notes.txt")));
        assert_eq!(app.pending_delete.as_deref(), Some(dir.join("notes.txt").as_path()));
        assert!(dir.join("notes.txt").exists(), "nothing is deleted before the answer");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_failed_rename_reports_an_error() {
        let dir = folder_with_notes("explorer_rename_fail");
        let mut app = TextEditorApp::default();
        app.apply_explorer_action(ExplorerAction::Rename {
            from: dir.join("missing.txt"),
            name: "x.txt".into(),
        });
        assert!(matches!(app.status_message, Some((_, true))));
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn test_toggle_explorer_hides_and_shows_the_sidebar() {
        let dir = folder_with_notes("toggle_explorer");
        let mut app = TextEditorApp {
            explorer: Some(Explorer::new(dir.clone())),
            show_sidebar: true,
            ..Default::default()
        };

        app.toggle_explorer();
        assert!(!app.show_sidebar);
        app.toggle_explorer();
        assert!(app.show_sidebar);
        assert!(app.explorer.is_some(), "toggling keeps the open folder");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Clicking a file in the tree opens it, and clicking it again focuses
    /// its tab instead of opening a second one.
    #[test]
    fn test_tree_click_opens_a_file_once() {
        let dir = folder_with_notes("tree_click");
        let notes = dir.join("notes.txt");
        let mut app = TextEditorApp::default();
        app.open_new_tab();
        app.active_tab_mut().text_content = "unsaved".to_string();
        let mut explorer = Explorer::new(dir.clone());
        let ctx = egui::Context::default();

        let mut tree = |events| {
            let mut response = None;
            run_frame_with_events(&ctx, events, |ui| {
                response = Some(file_browser::show(ui, &mut explorer, None, None, &I18n::builtin()));
            });
            response.expect("show ran")
        };
        let (path, row) = tree(Vec::new()).rows[0].clone();
        assert_eq!(path, notes);
        let opened = tree(click_events(row.center()))
            .open_file
            .expect("the notes row was clicked");
        assert_eq!(opened, notes);

        app.trigger_open_specific_file(opened.clone());
        let tabs = app.tabs.len();
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&notes));
        app.active_tab_index = 0;
        app.trigger_open_specific_file(opened);
        assert_eq!(app.tabs.len(), tabs, "no duplicate tab");
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&notes));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A fresh document is empty and shows the translated placeholder.
    #[test]
    fn test_new_document_is_empty_with_a_placeholder_hint() {
        let app = TextEditorApp::default();
        assert!(app.active_tab().text_content.is_empty());
        assert!(app.active_tab().is_pristine());

        let ctx = egui::Context::default();
        let mut text = String::new();
        let hint = app.i18n.t("editor.placeholder");
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| {
            super::render_editor(ui, &mut text, None, false, true, hint);
        });
        assert!(painted_text(&shapes, "Ketik sesuatu di sini...").is_some());
        assert!(text.is_empty(), "the hint never enters the buffer");
    }

    #[test]
    fn test_sidebar_switches_between_explorer_and_source_control() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp {
            explorer: Some(Explorer::new(std::env::temp_dir())),
            show_sidebar: true,
            ..Default::default()
        };

        app.apply_shortcut(&ctx, ShortcutAction::SourceControl);
        assert!(app.show_sidebar);
        assert_eq!(app.sidebar_view, SidebarView::SourceControl);
        // Ctrl+B hides and brings back the same view.
        app.apply_shortcut(&ctx, ShortcutAction::ToggleSidebar);
        assert!(!app.show_sidebar);
        app.apply_shortcut(&ctx, ShortcutAction::ToggleSidebar);
        assert!(app.show_sidebar);
        assert_eq!(app.sidebar_view, SidebarView::SourceControl);

        app.toggle_explorer();
        assert_eq!(app.sidebar_view, SidebarView::Explorer);
        assert!(app.show_sidebar);
        app.toggle_explorer();
        assert!(!app.show_sidebar);
    }

    #[test]
    fn test_ctrl_shift_g_is_source_control_not_goto_line() {
        let ctx = egui::Context::default();
        let event = egui::Event::Key {
            key: egui::Key::G,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        };
        let input = egui::RawInput {
            events: vec![event],
            ..Default::default()
        };
        let mut action = None;
        let mut output = ctx.run_ui(input, |ui| action = ui.ctx().input_mut(consume_shortcut));
        output.textures_delta.clear();
        assert_eq!(action, Some(ShortcutAction::SourceControl));
    }

    #[test]
    fn test_blame_column_names_the_author_once_the_file_is_saved() {
        let Some(repo) = crate::git::temp_repo("app_blame") else { return };
        let file = repo.root().join("a.txt");
        fs::write(&file, "one\ntwo\n").unwrap();
        repo.stage_all().unwrap();
        repo.commit("first").unwrap();

        let ctx = egui::Context::default();
        let mut app = TextEditorApp {
            explorer: Some(Explorer::new(repo.root().to_path_buf())),
            show_blame: true,
            ..Default::default()
        };
        app.open_file_in_tab(file.clone());
        poll_git_until(&mut app, &ctx, |app| app.git.status.is_some());
        // Every painted text with the clip rect it is shown through.
        let frame = |app: &mut TextEditorApp| -> Vec<(String, egui::Rect, egui::Rect)> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let mut frame = eframe::Frame::_new_kittest();
                eframe::App::ui(app, ui, &mut frame);
            });
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        egui::Rect::from_min_size(t.pos, t.galley.size()),
                        c.clip_rect,
                    )),
                    _ => None,
                })
                .collect()
        };
        let names = |shapes: &[(String, egui::Rect, egui::Rect)]| -> Vec<String> {
            shapes.iter().map(|(t, _, _)| t.clone()).collect()
        };
        // The first frame asks git for the blame; it is painted once it arrives.
        let mut shapes = frame(&mut app);
        for _ in 0..250 {
            if shapes.iter().any(|(t, _, _)| t.starts_with("Test · ")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            shapes = frame(&mut app);
        }
        let labels: Vec<_> = shapes.iter().filter(|(t, _, _)| t.starts_with("Test · ")).collect();
        assert_eq!(labels.len(), 2, "{:?}", names(&shapes));
        // The strip sits left of the editor's scroll area: the labels must be
        // clipped to the strip, not to the scroll area, or nothing shows.
        for (text, rect, clip) in &labels {
            assert!(
                clip.width() > 0.0 && clip.contains_rect(*rect),
                "{text} at {rect:?} is cut off by clip {clip:?}"
            );
        }
        // Unsaved edits replace the column with a note.
        app.active_tab_mut().text_content.push_str("three\n");
        let texts = names(&frame(&mut app));
        assert!(texts.iter().any(|t| t.contains("Simpan dulu")), "{texts:?}");
        assert!(!texts.iter().any(|t| t.starts_with("Test · ")));
        let _ = fs::remove_dir_all(repo.root());
    }

    /// The editor's right-click menu toggles the bookmark of the line under
    /// the pointer: "Tambah Bookmark" adds it, "Hapus Bookmark" removes it.
    #[test]
    fn test_context_menu_toggles_the_bookmark_of_the_clicked_line() {
        let mut app = TextEditorApp::default();
        let doc = "alpha\nbeta\ngamma";
        app.active_tab_mut().text_content = doc.into();
        let ctx = egui::Context::default();
        let id = app.editor_id();
        let frame = |app: &mut TextEditorApp, events| {
            run_frame_with_events(&ctx, events, |ui| {
                let tab = &mut app.tabs[0];
                let (_, editor, _) = super::render_editor_with(
                    ui,
                    &mut tab.text_content,
                    None,
                    false,
                    true,
                    "",
                    Some(id),
                    EditorRequest::default(),
                    None,
                    &mut tab.bookmarks,
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
                app.show_editor_context_menu(ui.ctx(), &editor);
            })
        };
        let (galley, _) = painted_text(&frame(&mut app, Vec::new()), doc).expect("text painted");
        let line2 = egui::pos2(galley.left() + 4.0, galley.center().y);
        // Right-clicks line 2 and clicks the menu item `label`.
        let toggle_via_menu = |app: &mut TextEditorApp, label: &str| {
            let right = |pressed| egui::Event::PointerButton {
                pos: line2,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(app, vec![egui::Event::PointerMoved(line2), right(true)]);
            frame(app, vec![right(false)]);
            let (item, _) = painted_text(&frame(app, Vec::new()), label)
                .unwrap_or_else(|| panic!("menu item {label:?}"));
            frame(app, click_events(item.center()));
            // The closed menu still covers line 2 for one frame.
            frame(app, Vec::new());
        };

        toggle_via_menu(&mut app, "Tambah Bookmark");
        assert_eq!(
            app.active_tab().bookmarks.lines().collect::<Vec<_>>(),
            vec![2]
        );
        toggle_via_menu(&mut app, "Hapus Bookmark");
        assert_eq!(app.active_tab().bookmarks.len(), 0);
    }

    /// A bookmarked line gets a marker in the gutter, left of its number.
    #[test]
    fn test_bookmarked_line_is_marked_in_the_gutter() {
        let ctx = egui::Context::default();
        let mut text = "alpha\nbeta\ngamma".to_string();
        let mut bookmarks = Bookmarks::default();
        bookmarks.toggle(2, &text);
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let request = EditorRequest::default();
                super::render_editor_with(
                    ui,
                    &mut text,
                    None,
                    false,
                    true,
                    "",
                    None,
                    request,
                    None,
                    &mut bookmarks,
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
            });
        });
        let color = crate::theme::active(&ctx).gutter.bookmark;
        let marks: Vec<egui::Rect> = shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) if rect.fill == color => Some(rect.rect),
                _ => None,
            })
            .collect();
        assert_eq!(marks.len(), 1, "one bookmarked line");
        let (number, _) = painted_number(&shapes, 2).expect("line 2 numbered");
        assert!(
            (marks[0].center().y - number.center().y).abs() < 1.0,
            "level with line 2"
        );
        assert!(marks[0].right() < number.left());
    }

    /// Lines typed above a bookmark push it down with its line.
    #[test]
    fn test_bookmarks_follow_lines_typed_above_them() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique(("editor", 0));
        let mut text = "alpha\nbeta".to_string();
        let mut bookmarks = Bookmarks::default();
        bookmarks.toggle(2, &text);
        let mut frame = |events, request: EditorRequest| {
            let mut request = Some(request);
            run_frame_with_events(&ctx, events, |ui| {
                let request = request.take().unwrap_or_default();
                super::render_editor_with(
                    ui,
                    &mut text,
                    None,
                    false,
                    true,
                    "",
                    Some(id),
                    request,
                    None,
                    &mut bookmarks,
                    &LineMarks::default(),
                    None,
                    &mut LayoutCache::default(),
                );
            });
        };
        frame(
            Vec::new(),
            EditorRequest {
                focus: true,
                select: Some((0, 0)),
                ..Default::default()
            },
        );
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![enter], EditorRequest::default());
        assert_eq!(text, "\nalpha\nbeta");
        assert_eq!(bookmarks.lines().collect::<Vec<_>>(), vec![3]);
    }

    /// The list shows each bookmarked line with its text; picking one puts
    /// the caret there and leaves the list open.
    #[test]
    fn test_bookmark_list_jumps_to_the_picked_line() {
        let mut app = TextEditorApp::default();
        app.active_tab_mut().text_content = "alpha\n  beta\ngamma".into();
        app.toggle_bookmark(3);
        app.toggle_bookmark(2);
        assert_eq!(app.bookmarked_rows(), vec![(2, "  beta"), (3, "gamma")]);

        app.show_bookmarks = true;
        let ctx = egui::Context::default();
        let frame = |app: &mut TextEditorApp, events| {
            run_frame_with_events(&ctx, events, |ui| app.show_bookmarks_window(ui.ctx()))
        };
        // A window is sized, unseen, on its first frame.
        frame(&mut app, Vec::new());
        let (row, _) =
            painted_text(&frame(&mut app, Vec::new()), "Baris 3: gamma").expect("row of line 3");
        assert!(
            painted_text(&frame(&mut app, Vec::new()), "Baris 2: beta").is_some(),
            "text trimmed"
        );

        frame(&mut app, click_events(row.center()));
        assert_eq!(
            app.editor_request.goto,
            Some(13),
            "caret at the start of line 3"
        );
        assert!(app.show_bookmarks);
    }

    #[test]
    fn test_english_translates_title_status_and_menus() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        assert!(app.i18n.select("en"));
        assert_eq!(app.window_title(), "[New Document] - Red Text Editor");

        let ctx = egui::Context::default();
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_view_menu(ui));
        for label in ["Word Wrap", "Line Numbers", "Language", "Interface Language"] {
            assert!(painted_text(&shapes, label).is_some(), "View menu lacks {label}");
        }
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_status_bar(ui));
        assert!(painted_text(&shapes, "Document: [New Document]").is_some());
    }

    /// The View menu offers the zoom commands, and the status bar shows the
    /// size when it is not the default one.
    #[test]
    fn test_the_view_menu_offers_the_zoom_commands() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        assert!(app.i18n.select("en"));
        let ctx = egui::Context::default();
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_view_menu(ui));
        assert!(painted_text(&shapes, "Zoom").is_some(), "View menu lacks Zoom");

        // The size is only shown when it is not the default one.
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_status_bar(ui));
        assert!(painted_text(&shapes, "Font size: 100%").is_none());

        app.font_size = 20.0;
        let shapes = run_frame_with_events(&ctx, Vec::new(), |ui| app.show_status_bar(ui));
        assert!(painted_text(&shapes, "Font size: 154%").is_some());
    }

    #[test]
    fn test_plain_text_label_is_translated() {
        let mut app = TextEditorApp::default();
        assert_eq!(app.language_label(Language::PlainText), "Teks Biasa");
        app.i18n.select("en");
        assert_eq!(app.language_label(Language::PlainText), "Plain Text");
        assert_eq!(app.language_label(Language::Rust), "Rust");
    }

    /// An in-memory stand-in for eframe's on-disk storage.
    #[derive(Default)]
    struct MemoryStorage(std::collections::HashMap<String, String>);

    impl eframe::Storage for MemoryStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }

    #[test]
    fn test_save_remembers_the_interface_language() {
        let mut app = TextEditorApp::default();
        app.i18n.select("en");
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        assert_eq!(
            eframe::Storage::get_string(&storage, super::UI_LANGUAGE_KEY).as_deref(),
            Some("en")
        );
    }

    #[test]
    fn test_save_remembers_the_editor_settings() {
        let mut app = TextEditorApp::default();
        app.editor_settings.tab_size = 2;
        app.editor_settings.format_on_save = true;
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        let text = eframe::Storage::get_string(&storage, super::EDITOR_SETTINGS_KEY);
        assert_eq!(EditorSettings::from_storage(text.as_deref()), app.editor_settings);
    }

    fn history_of(app: &TextEditorApp) -> Vec<(PathBuf, EntryKind)> {
        app.history
            .entries()
            .iter()
            .map(|entry| (entry.path.clone(), entry.kind))
            .collect()
    }

    #[test]
    fn test_opened_files_and_folders_are_recorded_newest_first() {
        let dir = history_folder("record");
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(a.clone());
        app.open_file_in_tab(b.clone());
        app.open_folder(dir.clone());
        // Opened again: it moves to the front.
        app.open_file_in_tab(a.clone());
        assert_eq!(
            history_of(&app),
            vec![
                (a, EntryKind::File),
                (dir.clone(), EntryKind::Folder),
                (b, EntryKind::File),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_opening_a_folder_resets_tabs_and_search() {
        let dir = history_folder("reset");
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(a.clone());
        app.open_file_in_tab(b.clone());
        app.active_tab_mut().text_content = "edited".into();
        app.search.visible = true;
        app.search.query = "needle".into();
        app.search.include = "*.rs".into();
        app.search.searched = true;

        app.open_folder(dir.clone());

        // Saved tabs go; the unsaved one stays so no work is lost.
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&b));
        assert_eq!(app.active_tab_index, 0);
        assert!(!app.search.visible);
        assert!(app.search.query.is_empty());
        assert!(app.search.include.is_empty());
        assert!(!app.search.searched);
        assert!(app.search.hits.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_opening_a_folder_with_only_saved_tabs_leaves_a_blank_editor() {
        let dir = history_folder("reset_clean");
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(dir.join("a.txt"));
        app.open_folder(dir.clone());
        assert_eq!(app.tabs.len(), 1);
        assert!(app.active_tab().is_pristine());
        assert!(!app.show_welcome);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_files_that_fail_to_open_are_not_recorded() {
        let missing = std::env::temp_dir().join("rred_history_no_such_file.txt");
        let _ = fs::remove_file(&missing);
        let mut app = TextEditorApp::default();
        // Once into the blank tab, once into a new tab beside an edited one.
        app.open_file_in_tab(missing.clone());
        app.active_tab_mut().text_content = "edited".into();
        app.open_file_in_tab(missing);
        assert!(app.history.is_empty());
        assert!(matches!(app.status_message, Some((_, true))));
    }

    #[test]
    fn test_open_recent_reopens_files_and_folders() {
        let dir = history_folder("reopen");
        let a = dir.join("a.txt");
        let mut app = TextEditorApp::default();
        app.open_recent(Entry {
            path: dir.clone(),
            kind: EntryKind::Folder,
        });
        assert_eq!(
            app.explorer.as_ref().map(Explorer::root),
            Some(dir.as_path())
        );
        assert!(app.show_sidebar);

        app.open_recent(Entry {
            path: a.clone(),
            kind: EntryKind::File,
        });
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&a));
        assert_eq!(app.active_tab().text_content, "a");
        assert_eq!(
            history_of(&app),
            vec![(a, EntryKind::File), (dir.clone(), EntryKind::Folder)]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_recent_of_a_missing_path_reports_it_and_drops_it() {
        let dir = history_folder("missing");
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(dir.join("a.txt"));
        app.open_folder(dir.clone());
        app.close_tab(0);
        app.explorer = None;
        fs::remove_dir_all(&dir).unwrap();

        for entry in app.history.entries().to_vec() {
            let path = entry.path.display().to_string();
            app.open_recent(entry);
            let message = app.i18n.tf("msg.recent_missing", &[("path", &path)]);
            assert_eq!(app.status_message, Some((message, true)));
        }
        assert!(app.history.is_empty(), "missing entries are dropped");
        assert!(app.active_tab().is_pristine(), "no file was opened");
        assert!(app.explorer.is_none(), "no folder was opened");
    }

    /// Runs one frame of auto-save at egui time `time`, with the window
    /// focused or not.
    fn autosave_frame(ctx: &egui::Context, app: &mut TextEditorApp, time: f64, focused: bool) {
        let input = egui::RawInput {
            time: Some(time),
            focused,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.autosave(ui.ctx()));
        output.textures_delta.clear();
    }

    /// Auto-save writes once the typing pauses, not before.
    #[test]
    fn test_auto_save_waits_for_the_pause_then_writes() {
        let dir = history_folder("autosave_pause");
        let path = dir.join("a.txt");
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        assert!(!app.auto_save, "off until the user asks for it");
        app.toggle_auto_save();
        app.active_tab_mut().text_content = "edited".to_owned();

        // The edit starts the pause at t=10; nothing is written before it
        // runs out.
        autosave_frame(&ctx, &mut app, 10.0, true);
        autosave_frame(&ctx, &mut app, 10.5, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a", "saved too early");
        assert!(app.active_tab().is_dirty());

        autosave_frame(&ctx, &mut app, 11.1, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
        assert!(!app.active_tab().is_dirty(), "the tab is clean again");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_explicit_save_trims_and_formats_when_on() {
        let dir = history_folder("save_trim_format");
        let path = dir.join("a.json");
        fs::write(&path, "{}").unwrap();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.editor_settings.trim_trailing_whitespace = true;
        app.editor_settings.format_on_save = true;
        app.active_tab_mut().text_content = "{\"a\":1}   ".to_owned();
        assert!(app.save());
        let expected = prettify::prettify(Language::Json, "{\"a\":1}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(app.active_tab().text_content, expected, "the editor shows what was saved");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_explicit_save_leaves_the_text_alone_when_off() {
        let dir = history_folder("save_plain");
        let path = dir.join("a.json");
        fs::write(&path, "{}").unwrap();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.active_tab_mut().text_content = "{\"a\":1}   ".to_owned();
        assert!(app.save());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}   ");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_a_failing_formatter_still_saves_and_reports() {
        let dir = history_folder("save_bad_json");
        let path = dir.join("a.json");
        fs::write(&path, "{}").unwrap();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.editor_settings.format_on_save = true;
        app.active_tab_mut().text_content = "{ not json".to_owned();
        assert!(app.save());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
        let (_, is_error) = app.status_message.clone().unwrap();
        assert!(is_error, "the formatter's failure is reported, not 'Saved'");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_auto_save_neither_trims_nor_formats() {
        let dir = history_folder("autosave_no_trim");
        let path = dir.join("a.txt");
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.editor_settings.trim_trailing_whitespace = true;
        app.toggle_auto_save();
        app.active_tab_mut().text_content = "edited  ".to_owned();
        autosave_frame(&ctx, &mut app, 10.0, true);
        autosave_frame(&ctx, &mut app, 11.1, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited  ");
        let _ = fs::remove_dir_all(dir);
    }

    /// A typing pause that never comes still saves when the window loses
    /// focus.
    #[test]
    fn test_auto_save_writes_when_the_window_loses_focus() {
        let dir = history_folder("autosave_focus");
        let path = dir.join("a.txt");
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.toggle_auto_save();
        app.active_tab_mut().text_content = "edited".to_owned();

        autosave_frame(&ctx, &mut app, 10.0, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a", "still typing");
        autosave_frame(&ctx, &mut app, 10.2, false);
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
        let _ = fs::remove_dir_all(dir);
    }

    /// A file another program changed is the conflict dialog's job: auto-save
    /// leaves it alone.
    #[test]
    fn test_auto_save_leaves_a_file_changed_on_disk_alone() {
        let dir = history_folder("autosave_conflict");
        let path = dir.join("a.txt");
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.toggle_auto_save();
        app.active_tab_mut().text_content = "mine".to_owned();
        // Another program writes the file after the tab read it.
        fs::write(&path, "theirs").unwrap();

        autosave_frame(&ctx, &mut app, 10.0, true);
        autosave_frame(&ctx, &mut app, 11.5, true);

        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs");
        assert!(app.active_tab().is_dirty(), "the edit waits for the user");
        let _ = fs::remove_dir_all(dir);
    }

    /// Turning auto-save on with edits already made saves them once the
    /// typing pauses too, not only after the next edit.
    #[test]
    fn test_enabling_auto_save_saves_what_was_already_unsaved() {
        let dir = history_folder("autosave_late");
        let path = dir.join("a.txt");
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(path.clone());
        app.active_tab_mut().text_content = "edited".to_owned();

        // Off: nothing is scheduled, and the file is left as it was.
        autosave_frame(&ctx, &mut app, 5.0, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a");

        app.toggle_auto_save();
        autosave_frame(&ctx, &mut app, 6.0, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a", "saved at once");
        autosave_frame(&ctx, &mut app, 7.1, true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
        let _ = fs::remove_dir_all(dir);
    }

    /// An untitled tab has nowhere to save to; auto-save leaves it dirty.
    #[test]
    fn test_auto_save_leaves_an_untitled_tab_alone() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.toggle_auto_save();
        app.active_tab_mut().text_content = "draft".to_owned();

        autosave_frame(&ctx, &mut app, 10.0, true);
        autosave_frame(&ctx, &mut app, 11.5, true);

        assert!(app.active_tab().is_dirty());
        assert!(app.active_tab().current_path.is_none());
    }

    #[test]
    fn test_auto_save_is_saved_and_restored() {
        let mut app = TextEditorApp::default();
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        assert!(!saved_auto_save(Some(&storage)), "off by default");

        app.auto_save = true;
        eframe::App::save(&mut app, &mut storage);
        assert!(saved_auto_save(Some(&storage)));
        assert!(!saved_auto_save(None));
    }

    /// Go to Symbol lists a Markdown document's headings, and a JavaScript
    /// file's functions; Go to Definition stays a code-only command.
    #[test]
    fn test_go_to_symbol_covers_markdown_and_javascript() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "# Guide\n\n## Install\n".to_owned();
        app.active_tab_mut().active_language = Language::Markdown;
        app.open_symbol_picker();
        assert!(app.symbol_picker.visible, "no outline for Markdown");
        let names: Vec<&str> =
            app.symbol_picker.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Guide", "Install"]);

        // A heading is no identifier: Go to Definition does nothing.
        app.symbol_picker.visible = false;
        app.goto_definition(&ctx, Some(3));
        assert!(!app.search.visible, "a heading was looked up as a definition");

        app.active_tab_mut().text_content = "function load() {}\nload();\n".to_owned();
        app.active_tab_mut().active_language = Language::JavaScript;
        app.open_symbol_picker();
        let names: Vec<&str> =
            app.symbol_picker.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["load"]);
        // Go to Definition on the call jumps to the function's line.
        app.symbol_picker.visible = false;
        app.goto_definition(&ctx, Some(20));
        assert_eq!(app.editor_request.goto, Some(0), "did not jump to line 1");
    }

    /// Dropping a file on the window opens it in a tab, from the start page
    /// too.
    #[test]
    fn test_a_dropped_file_opens_in_a_tab() {
        let dir = history_folder("dropped_file");
        let path = dir.join("a.txt");
        let mut app = TextEditorApp::default();
        assert!(app.show_welcome, "the start page is the default");

        app.open_dropped(vec![path.clone()]);

        assert!(!app.show_welcome, "the drop left the start page");
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&path));
        assert_eq!(app.active_tab().text_content, "a");
        assert_eq!(app.history.entries().len(), 1, "the file is recent");
        let _ = fs::remove_dir_all(dir);
    }

    /// A dropped folder becomes the workspace, and the files dropped beside
    /// it are still open afterwards: folders are handled first, so the
    /// switch to the new workspace does not close them again.
    #[test]
    fn test_a_dropped_folder_becomes_the_workspace_beside_its_files() {
        let dir = history_folder("dropped_folder");
        let (old, file) = (dir.join("b.txt"), dir.join("a.txt"));
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(old.clone());

        app.open_dropped(vec![file.clone(), dir.clone()]);

        let root = app.explorer.as_ref().map(|e| e.root().to_path_buf());
        assert_eq!(root, Some(dir.clone()), "the folder did not become the workspace");
        assert!(
            app.tabs.iter().any(|t| t.current_path.as_ref() == Some(&file)),
            "the dropped file is not open"
        );
        assert!(
            !app.tabs.iter().any(|t| t.current_path.as_ref() == Some(&old)),
            "the old workspace's saved tab stayed open"
        );
        assert_eq!(app.sidebar_view, SidebarView::Explorer);
        let _ = fs::remove_dir_all(dir);
    }

    /// Closing the diff view with the folder it belongs to matters: the view
    /// is indexed by tab, and the new folder replaces the tabs.
    #[test]
    fn test_opening_a_folder_closes_the_diff_view() {
        let dir = history_folder("dropped_diff");
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_file_in_tab(dir.join("a.txt"));
        let ctx = egui::Context::default();
        app.toggle_diff_view(&ctx, Against::File { path: dir.join("b.txt"), text: "b".to_owned() });
        assert!(app.diff_view.is_some(), "the diff view did not open");

        app.open_folder(dir.clone());

        assert!(app.diff_view.is_none(), "the diff view outlived its tab");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_theme_is_saved_and_restored() {
        let mut app = TextEditorApp::default();
        assert_eq!(app.theme, ThemeId::System);
        app.theme = ThemeId::SolarizedDark;
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        assert_eq!(
            eframe::Storage::get_string(&storage, super::THEME_KEY).as_deref(),
            Some("solarized-dark")
        );
        assert_eq!(saved_theme(Some(&storage)), ThemeId::SolarizedDark);
        assert_eq!(saved_theme(None), ThemeId::System);
    }

    #[test]
    fn test_the_font_size_is_saved_and_restored() {
        let mut app = TextEditorApp::default();
        assert_eq!(app.font_size, zoom::DEFAULT_SIZE);
        app.font_size = 18.0;
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        assert_eq!(
            eframe::Storage::get_string(&storage, super::FONT_SIZE_KEY).as_deref(),
            Some("18.0")
        );
        assert_eq!(saved_font_size(Some(&storage)), 18.0);
        assert_eq!(saved_font_size(None), zoom::DEFAULT_SIZE);
    }

    /// A size that is out of range in the setting is brought back in, so a
    /// corrupt setting cannot make the text unreadable.
    #[test]
    fn test_a_saved_font_size_out_of_range_is_clamped() {
        let mut storage = MemoryStorage::default();
        eframe::Storage::set_string(&mut storage, super::FONT_SIZE_KEY, "1000".into());
        assert_eq!(saved_font_size(Some(&storage)), zoom::MAX_SIZE);
        eframe::Storage::set_string(&mut storage, super::FONT_SIZE_KEY, "not a number".into());
        assert_eq!(saved_font_size(Some(&storage)), zoom::DEFAULT_SIZE);
    }

    #[test]
    fn test_zooming_makes_the_font_bigger_and_smaller() {
        let mut app = TextEditorApp::default();
        app.zoom(1);
        assert_eq!(app.font_size, zoom::DEFAULT_SIZE + zoom::STEP as f32);
        app.zoom(-1);
        assert_eq!(app.font_size, zoom::DEFAULT_SIZE);
        app.zoom(5);
        assert_eq!(app.font_size, zoom::DEFAULT_SIZE + 5.0 * zoom::STEP as f32);
    }

    #[test]
    fn test_zooming_stops_at_the_ends() {
        let mut app = TextEditorApp { font_size: zoom::MAX_SIZE, ..Default::default() };
        app.zoom(1);
        assert_eq!(app.font_size, zoom::MAX_SIZE);
        app.font_size = zoom::MIN_SIZE;
        app.zoom(-1);
        assert_eq!(app.font_size, zoom::MIN_SIZE);
    }

    #[test]
    fn test_resetting_the_zoom_returns_to_the_default_size() {
        let mut app = TextEditorApp::default();
        app.zoom(10);
        app.reset_zoom();
        assert_eq!(app.font_size, zoom::DEFAULT_SIZE);
    }

    /// The font size reaches egui's monospace text style, so every part of
    /// the editor that draws code uses it.
    #[test]
    fn test_a_frame_writes_the_font_size_into_the_style() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { font_size: 20.0, ..Default::default() };
        run_frame_with_events(&ctx, Vec::new(), |ui| app.apply_font_size(ui));
        let font = ctx.global_style().text_styles[&egui::TextStyle::Monospace].clone();
        assert_eq!(font.size, 20.0);
    }

    /// `Ctrl` + scroll makes the text bigger, and the scroll is taken out of
    /// the input so the editor does not scroll as well.
    #[test]
    fn test_ctrl_scroll_makes_the_text_bigger() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::COMMAND,
        };
        run_frame_with_events(&ctx, vec![wheel], |ui| app.zoom_with_wheel(ui.ctx()));
        assert!(app.font_size > zoom::DEFAULT_SIZE, "{}", app.font_size);
    }

    /// A scroll without the command key is left alone: it scrolls.
    #[test]
    fn test_scroll_without_the_command_key_does_not_zoom() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        };
        run_frame_with_events(&ctx, vec![wheel], |ui| app.zoom_with_wheel(ui.ctx()));
        assert_eq!(app.font_size, zoom::DEFAULT_SIZE);
    }

    /// The zoom shortcuts reach the app and change the font size.
    #[test]
    fn test_the_zoom_shortcuts_change_the_font_size() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        let press = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        for (key, want) in [
            (egui::Key::Plus, zoom::DEFAULT_SIZE + zoom::STEP as f32),
            (egui::Key::Minus, zoom::DEFAULT_SIZE),
            (egui::Key::Num0, zoom::DEFAULT_SIZE),
        ] {
            let mut action = None;
            run_frame_with_events(&ctx, vec![press(key)], |ui| {
                action = ui.ctx().input_mut(crate::shortcuts::consume_shortcut);
            });
            assert_eq!(action, Some(match key {
                egui::Key::Plus => ShortcutAction::ZoomIn,
                egui::Key::Minus => ShortcutAction::ZoomOut,
                _ => ShortcutAction::ZoomReset,
            }));
            app.apply_shortcut(&ctx, action.expect("a shortcut"));
            assert_eq!(app.font_size, want, "{key:?}");
        }
    }

    /// The whole point of the font size: the text the editor paints grows
    /// and shrinks with it.
    #[test]
    fn test_the_editor_text_grows_with_the_font_size() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "hello".into();
        let frame = |app: &mut TextEditorApp| {
            run_frame_with_events(&ctx, Vec::new(), |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            })
        };
        let width = |app: &mut TextEditorApp| {
            let shapes = frame(app);
            painted_text(&shapes, "hello")
                .expect("the editor painted its text")
                .0
                .width()
        };

        let small = width(&mut app);
        app.zoom(6);
        let big = width(&mut app);
        assert!(big > small, "the text did not grow: {small} vs {big}");
    }

    /// The gutter, the diff view and the terminal draw their text in the
    /// monospace font, so one size moves all of them.
    #[test]
    fn test_the_font_size_reaches_every_part_that_draws_code() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { font_size: 20.0, ..Default::default() };
        run_frame_with_events(&ctx, Vec::new(), |ui| app.apply_font_size(ui));
        let font = ctx.global_style().text_styles[&egui::TextStyle::Monospace].clone();
        assert_eq!(font.size, 20.0);
        // The style every one of them resolves its monospace font from.
        let resolved = egui::TextStyle::Monospace.resolve(&ctx.global_style());
        assert_eq!(resolved.size, 20.0);
        assert_eq!(resolved.family, font.family);
    }

    #[test]
    fn test_a_frame_applies_the_chosen_theme() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        let frame = |app: &mut TextEditorApp| {
            run_frame_with_events(&ctx, Vec::new(), |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            });
        };
        app.theme = ThemeId::EightiesDark;
        frame(&mut app);
        assert_eq!(theme::active(&ctx), ThemeId::EightiesDark.theme());
        assert_eq!(app.highlighter.theme_name(), "base16-eighties.dark");

        app.theme = ThemeId::LightModern;
        frame(&mut app);
        assert_eq!(ctx.theme(), egui::Theme::Light);
        assert_eq!(app.highlighter.theme_name(), "InspiredGitHub");
    }

    #[test]
    fn test_history_is_saved_and_restored() {
        let mut app = TextEditorApp::default();
        app.history
            .record(PathBuf::from("/project"), EntryKind::Folder);
        app.history
            .record(PathBuf::from("/project/a.rs"), EntryKind::File);
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        assert!(eframe::Storage::get_string(&storage, super::HISTORY_KEY).is_some());
        assert_eq!(saved_history(Some(&storage)), app.history);
        assert_eq!(saved_history(None), History::default());
    }

    #[test]
    fn test_session_is_saved_and_restored() {
        let dir = std::env::temp_dir().join("rred_test_app_session");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        let mut app = TextEditorApp::default();
        app.open_folder(dir.clone());
        app.open_file_in_tab(file.clone());
        app.active_tab_mut().caret = 7;
        app.active_tab_mut().scroll = 24.0;
        let mut storage = MemoryStorage::default();
        eframe::App::save(&mut app, &mut storage);
        assert!(eframe::Storage::get_string(&storage, SESSION_KEY).is_some());

        let session = saved_session(Some(&storage));
        assert_eq!(session.folder.as_ref(), Some(&dir));
        let paths: Vec<&PathBuf> = session.tabs.iter().map(|tab| &tab.path).collect();
        assert_eq!(paths, [&file]);
        assert_eq!((session.tabs[0].caret, session.tabs[0].scroll), (7, 24.0));
        assert_eq!(saved_session(None), Session::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Three hundred lines, tall enough to scroll.
    fn long_document() -> String {
        (0..300).map(|i| format!("line {i}\n")).collect()
    }

    /// How many editor galleys carry `text`: one per view of the document.
    fn views_of(shapes: &[egui::epaint::ClippedShape], text: &str) -> usize {
        fn walk(shape: &egui::Shape, text: &str) -> usize {
            match shape {
                egui::Shape::Vec(items) => items.iter().map(|item| walk(item, text)).sum(),
                egui::Shape::Text(shape) if shape.galley.text() == text => 1,
                _ => 0,
            }
        }
        shapes.iter().map(|clipped| walk(&clipped.shape, text)).sum()
    }

    /// Split Editor shows the document twice, side by side, each view with
    /// its own editor.
    #[test]
    fn test_split_editor_shows_the_document_twice() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "unique-line".to_owned();
        app.active_tab_mut().saved_content = "unique-line".to_owned();
        let shapes = |ctx: &egui::Context, app: &mut TextEditorApp| {
            run_frame_with_events(ctx, Vec::new(), |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            })
        };

        let single = shapes(&ctx, &mut app);
        assert_eq!(views_of(&single, "unique-line"), 1, "one view while whole");

        app.toggle_split();
        let split = shapes(&ctx, &mut app);
        assert_eq!(views_of(&split, "unique-line"), 2, "the document is not twice");
        // Both editors keep their own state.
        let main = egui::TextEdit::load_state(&ctx, app.editor_id_of(Pane::Main));
        let side = egui::TextEdit::load_state(&ctx, app.editor_id_of(Pane::Split));
        assert!(main.is_some() && side.is_some(), "a view has no state");

        app.toggle_split();
        let closed = shapes(&ctx, &mut app);
        assert_eq!(views_of(&closed, "unique-line"), 1, "the split did not close");
    }

    /// Clicking the second view moves the keyboard to it, so the status bar
    /// and the menus act there.
    #[test]
    fn test_the_second_view_can_take_the_keyboard() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "one\ntwo\nthree".to_owned();
        app.active_tab_mut().saved_content = "one\ntwo\nthree".to_owned();
        app.toggle_split();
        run_frame_with_events(&ctx, Vec::new(), |ui| {
            eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
        });
        assert_eq!(app.focused_pane, Pane::Main);

        // A click in the right-hand view.
        run_frame_with_events(&ctx, click_events(egui::pos2(600.0, 300.0)), |ui| {
            eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
        });
        assert_eq!(app.focused_pane, Pane::Split, "the click did not move the keyboard");
    }

    /// The two views scroll on their own: the wheel over one moves only
    /// that one.
    #[test]
    fn test_each_view_scrolls_on_its_own() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        let text = long_document();
        app.active_tab_mut().text_content = text.clone();
        app.active_tab_mut().saved_content = text;
        app.toggle_split();
        let frame = |ctx: &egui::Context, app: &mut TextEditorApp, events: Vec<egui::Event>| {
            run_frame_with_events(ctx, events, |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            })
        };
        let wheel = |at: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(at),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -1400.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        frame(&ctx, &mut app, Vec::new());
        // The right-hand view takes the keyboard, then the wheel scrolls it.
        // The pointer stays over it while egui's smooth scrolling runs out,
        // so no of it is left for the other view.
        frame(&ctx, &mut app, click_events(egui::pos2(600.0, 300.0)));
        assert_eq!(app.focused_pane, Pane::Split);
        frame(&ctx, &mut app, wheel(egui::pos2(600.0, 300.0)));
        // egui spreads a wheel notch over the frames that follow: let it run
        // out with the pointer still over the view it began in, or the rest
        // of it lands in the other view.
        for _ in 0..30 {
            frame(&ctx, &mut app, Vec::new());
        }
        let side = app.active_tab().scroll;
        assert!(side > 100.0, "the second view did not scroll: {side}");

        // The left view kept its own place, at the top.
        frame(&ctx, &mut app, click_events(egui::pos2(200.0, 120.0)));
        for _ in 0..3 {
            frame(&ctx, &mut app, Vec::new());
        }
        assert_eq!(app.focused_pane, Pane::Main);
        let main = app.active_tab().scroll;
        assert!(main < 1.0, "the first view moved too: {main}");
    }

    /// The frame records where the caret and the view are, so the session
    /// saves the position the tab was left at.
    #[test]
    fn test_the_frame_records_the_caret_and_scroll_for_the_session() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        let text = long_document();
        app.active_tab_mut().text_content = text.clone();
        app.active_tab_mut().saved_content = text;
        app.editor_request = EditorRequest { focus: true, select: Some((42, 42)), ..Default::default() };

        run_frame_with_events(&ctx, Vec::new(), |ui| {
            eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
        });

        assert_eq!(app.active_tab().caret, 42, "the caret is not recorded");
    }

    /// A tab restored from the session puts its caret back and opens at the
    /// offset it was left at, on its first frame only.
    #[test]
    fn test_a_restored_tab_opens_at_its_caret_and_scroll() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        let text = long_document();
        app.active_tab_mut().text_content = text.clone();
        app.active_tab_mut().saved_content = text;
        app.active_tab_mut().caret = 42;
        app.active_tab_mut().scroll = 600.0;
        app.active_tab_mut().restore_view = true;

        run_frame_with_events(&ctx, Vec::new(), |ui| {
            eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
        });

        let caret = egui::TextEdit::load_state(&ctx, app.editor_id())
            .and_then(|state| state.cursor.char_range())
            .map(|range| range.primary.index.0);
        assert_eq!(caret, Some(42), "the caret did not come back");
        assert!(!app.active_tab().restore_view, "the restore is applied once");
        assert!(
            (app.active_tab().scroll - 600.0).abs() < 1.0,
            "the view did not come back: {}",
            app.active_tab().scroll
        );
    }

    /// Scrolling the editor is part of the position: what the frame shows is
    /// what the session saves.
    #[test]
    fn test_scrolling_the_editor_is_recorded_for_the_session() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        let text = long_document();
        app.active_tab_mut().text_content = text.clone();
        app.active_tab_mut().saved_content = text;

        // The pointer over the editor, then the wheel rolling down.
        let events = vec![
            egui::Event::PointerMoved(egui::pos2(400.0, 300.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -300.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        run_frame_with_events(&ctx, events, |ui| {
            eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
        });

        assert!(
            app.active_tab().scroll > 0.0,
            "the scroll was not recorded: {}",
            app.active_tab().scroll
        );
    }

    /// View > Indent Guides and Render Whitespace reach the editor: the
    /// guides are thin lines, the whitespace marks are dots.
    #[test]
    fn test_the_view_toggles_paint_the_decorations() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        let text = "    a b\n".to_owned();
        app.active_tab_mut().text_content = text.clone();
        app.active_tab_mut().saved_content = text;
        let shapes = |ctx: &egui::Context, app: &mut TextEditorApp| {
            run_frame_with_events(ctx, Vec::new(), |ui| {
                eframe::App::ui(app, ui, &mut eframe::Frame::_new_kittest());
            })
        };
        // Guides are painted together in one `Shape::Vec`.
        fn count(shapes: &[egui::epaint::ClippedShape], what: fn(&egui::Shape) -> bool) -> usize {
            fn walk(shape: &egui::Shape, what: fn(&egui::Shape) -> bool) -> usize {
                match shape {
                    egui::Shape::Vec(items) => items.iter().map(|item| walk(item, what)).sum(),
                    _ => usize::from(what(shape)),
                }
            }
            shapes.iter().map(|clipped| walk(&clipped.shape, what)).sum()
        }
        let thin = |shapes: &[egui::epaint::ClippedShape]| {
            count(shapes, |shape| {
                matches!(shape, egui::Shape::Rect(rect) if rect.rect.width() <= 1.5 && rect.rect.height() > 2.0)
            })
        };
        let dots = |shapes: &[egui::epaint::ClippedShape]| {
            count(shapes, |shape| matches!(shape, egui::Shape::Circle(_)))
        };

        app.show_indent_guides = false;
        app.show_whitespace = false;
        let plain = shapes(&ctx, &mut app);

        app.show_indent_guides = true;
        let guides = shapes(&ctx, &mut app);
        assert!(thin(&guides) > thin(&plain), "no guide was painted");

        app.show_whitespace = true;
        let both = shapes(&ctx, &mut app);
        // The line holds five spaces: four of indentation, one between the
        // words.
        assert!(
            dots(&both) >= dots(&guides) + 5,
            "whitespace marks were not painted: {} to {}",
            dots(&guides),
            dots(&both)
        );
    }

    #[test]
    fn test_line_numbers_default_to_on() {
        assert!(TextEditorApp::default().show_line_numbers);
    }

    #[test]
    fn test_tab_bar_ui_rendering_and_interaction() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab(); // Tab 0 and Tab 1, both blank
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);

        let mut bar = None;
        run_frame_with_events(&ctx, Vec::new(), |ui| bar = Some(app.render_tab_bar(ui)));
        let tab_0 = bar.take().unwrap().tab_rects[0].center();

        run_frame_with_events(&ctx, click_events(tab_0), |ui| bar = Some(app.render_tab_bar(ui)));
        assert_eq!(app.active_tab_index, 0, "clicking tab 0 must activate it");
        let close_1 = bar.take().unwrap().close_rects[1].center();

        run_frame_with_events(&ctx, click_events(close_1), |ui| bar = Some(app.render_tab_bar(ui)));
        assert_eq!(app.tabs.len(), 1, "clicking tab 1's close slot must close it");
        assert_eq!(app.active_tab_index, 0);

        run_frame_with_events(&ctx, Vec::new(), |ui| bar = Some(app.render_tab_bar(ui)));
        let plus = bar.take().unwrap().new_tab_rect.center();

        run_frame_with_events(&ctx, click_events(plus), |ui| {
            app.render_tab_bar(ui);
        });
        assert_eq!(app.tabs.len(), 2, "clicking + must open a new tab");
        assert_eq!(app.active_tab_index, 1);
    }

    #[test]
    fn test_tab_view_carries_dirty_state_instead_of_a_title_marker() {
        let mut tab = DocumentTab::default_new();
        tab.text_content.push('!');
        tab.active_language = Language::Php;
        let view = tab.tab_view("[Dokumen Baru]");
        assert_eq!(view.title, "[Dokumen Baru]");
        assert!(view.dirty);
        assert_eq!(view.language, Language::Php);
        assert_eq!(view.tooltip, None);

        tab.current_path = Some(PathBuf::from("/tmp/x/index.php"));
        assert_eq!(tab.tab_view("[Dokumen Baru]").tooltip.as_deref(), Some("/tmp/x/index.php"));
    }

    #[test]
    fn test_tab_bar_close_dirty_tab_triggers_pending_action() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab();
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_tab_index, 1);
        app.tabs[1].text_content = "modified dirty content".to_string();
        assert!(app.tabs[1].is_dirty());

        // Frame 1: render tab bar
        run_frame_with_events(&ctx, Vec::new(), |ui| {
            app.render_tab_bar(ui);
        });

        // Click close button on dirty tab 1
        let click_close_tab_1 = vec![
            egui::Event::PointerMoved(egui::pos2(299.0, 17.0)),
            egui::Event::PointerButton {
                pos: egui::pos2(299.0, 17.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: egui::pos2(299.0, 17.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        run_frame_with_events(&ctx, click_close_tab_1, |ui| {
            app.render_tab_bar(ui);
        });

        // Tab 1 is dirty, so it should NOT be closed immediately; pending_action is set
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.pending_action, Some(PendingAction::CloseTab(1)));
    }

    #[test]
    fn test_new_window_command_starts_this_executable() {
        let command = new_window_command().expect("the executable is known");
        assert_eq!(
            Path::new(command.get_program()),
            std::env::current_exe().unwrap()
        );
        assert_eq!(command.get_args().count(), 0, "a plain second copy");
    }

    #[test]
    fn test_spawn_window_starts_a_process_or_reports_why_not() {
        // `--list` makes the test binary print its tests and exit at once.
        let mut quick = std::process::Command::new(std::env::current_exe().unwrap());
        quick.arg("--list").stdout(std::process::Stdio::null());
        assert!(spawn_window(quick).is_ok());
        let missing = std::process::Command::new("/no/such/rred_editor_binary");
        assert!(spawn_window(missing).is_err());
    }

    #[test]
    fn test_new_window_leaves_this_window_unchanged() {
        let dir = history_folder("new_window");
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(dir.join("a.txt"));
        app.open_file_in_tab(dir.join("b.txt"));
        app.active_tab_mut().text_content.push_str(" edited");
        app.open_folder(dir.clone());
        app.status_message = None;
        let (tabs, active, history) = (app.tabs.clone(), app.active_tab_index, app.history.clone());

        let mut spawned = 0;
        app.open_new_window_with(|| {
            spawned += 1;
            Ok(())
        });
        assert_eq!(spawned, 1);
        assert_eq!(app.tabs, tabs, "tabs, texts and unsaved edits stay");
        assert_eq!(app.active_tab_index, active);
        assert_eq!(app.history, history);
        assert_eq!(
            app.explorer.as_ref().map(Explorer::root),
            Some(dir.as_path())
        );
        assert_eq!(app.status_message, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_new_window_failure_is_reported() {
        let mut app = TextEditorApp::default();
        app.open_new_window_with(|| Err(std::io::Error::other("boom")));
        let message = app.i18n.tf("msg.new_window_failed", &[("error", "boom")]);
        assert_eq!(app.status_message, Some((message, true)));
        assert_eq!(app.tabs.len(), 1, "this window is unchanged");
    }

    #[test]
    fn test_tab_bar_dirty_indicator_in_title() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab();
        assert_eq!(app.tabs.len(), 2);
        assert!(!app.tabs[0].is_dirty());
        assert!(!app.tabs[1].is_dirty());

        app.tabs[0].text_content = "dirty buffer".to_string();
        assert!(app.tabs[0].is_dirty());

        let title_0 = format!(
            "{}{}",
            app.tabs[0].file_display_name("[Dokumen Baru]"),
            if app.tabs[0].is_dirty() { " *" } else { "" }
        );
        let title_1 = format!(
            "{}{}",
            app.tabs[1].file_display_name("[Dokumen Baru]"),
            if app.tabs[1].is_dirty() { " *" } else { "" }
        );

        assert_eq!(title_0, "[Dokumen Baru] *");
        assert_eq!(title_1, "[Dokumen Baru]");
    }

    #[test]
    fn test_multi_dirty_tab_exit_loop() {
        let dir = std::env::temp_dir().join("rred_multi_dirty_exit");
        let _ = fs::create_dir_all(&dir);
        let path1 = dir.join("tab1.txt");
        let path2 = dir.join("tab2.txt");
        let _ = fs::write(&path1, "initial 1");
        let _ = fs::write(&path2, "initial 2");

        let mut app = TextEditorApp::default();
        app.load_file(path1.clone());
        app.active_tab_mut().text_content = "modified 1".to_string();

        app.open_new_tab();
        app.load_file(path2.clone());
        app.active_tab_mut().text_content = "modified 2".to_string();

        assert_eq!(app.tabs.len(), 2);
        assert!(app.tabs[0].is_dirty());
        assert!(app.tabs[1].is_dirty());
        assert!(app.any_dirty());

        let ctx = egui::Context::default();

        // Trigger exit -> sets pending_action to Exit because any_dirty() is true
        app.trigger_exit(&ctx);
        assert_eq!(app.pending_action, Some(PendingAction::Exit));

        // First prompt handles the first dirty tab (tab 0)
        app.handle_modal_response(&ctx, ModalResponse::Save);

        // Tab 0 should now be saved and clean
        assert!(!app.tabs[0].is_dirty());
        assert_eq!(fs::read_to_string(&path1).unwrap(), "modified 1");

        // Tab 1 is still dirty, so pending_action is re-set to Exit (prompting next dirty tab)
        assert!(app.tabs[1].is_dirty());
        assert!(app.any_dirty());
        assert_eq!(app.pending_action, Some(PendingAction::Exit));

        // Second prompt handles tab 1
        app.handle_modal_response(&ctx, ModalResponse::Save);

        // Now tab 1 is saved and clean
        assert!(!app.tabs[1].is_dirty());
        assert_eq!(fs::read_to_string(&path2).unwrap(), "modified 2");
        assert!(!app.any_dirty());

        // No more dirty tabs -> pending_action is cleared and exit finishes
        assert_eq!(app.pending_action, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_no_markdown_preview_beside_the_graph() {
        let mut app = markdown_app();
        app.show_markdown_preview = true;
        assert!(app.previewing());
        app.git_graph = Some(GitGraphUi::default());
        assert!(!app.previewing());
    }

    fn markdown_app() -> TextEditorApp {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().current_path = Some(PathBuf::from("notes.md"));
        app.active_tab_mut().active_language = Language::Markdown;
        app.active_tab_mut().text_content = "# Title\n\nsome *text*".into();
        app
    }

    #[test]
    fn test_markdown_preview_toggles_only_on_markdown_tabs() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp::default();
        app.active_tab_mut().current_path = Some(PathBuf::from("main.rs"));
        assert!(!app.preview_available());
        app.apply_shortcut(&ctx, ShortcutAction::MarkdownPreview);
        assert!(!app.show_markdown_preview, "no preview for a non-Markdown tab");

        let mut app = markdown_app();
        assert!(app.preview_available());
        app.apply_shortcut(&ctx, ShortcutAction::MarkdownPreview);
        assert!(app.show_markdown_preview);
        app.apply_shortcut(&ctx, ShortcutAction::MarkdownPreview);
        assert!(!app.show_markdown_preview);
    }

    #[test]
    fn test_markdown_preview_follows_the_selected_language() {
        let mut app = TextEditorApp::default();
        assert!(!app.preview_available());
        app.active_tab_mut().language_override = Some(Language::Markdown);
        assert!(app.preview_available(), "picking Markdown enables the preview");
        app.active_tab_mut().active_language = Language::Markdown;
        app.active_tab_mut().language_override = Some(Language::PlainText);
        assert!(!app.preview_available(), "an override away from Markdown turns it off");
    }

    #[test]
    fn test_markdown_preview_choice_survives_switching_tabs() {
        let ctx = egui::Context::default();
        let mut app = markdown_app();
        app.apply_shortcut(&ctx, ShortcutAction::MarkdownPreview);
        app.open_new_tab();
        assert!(!app.preview_available(), "an untitled tab has no preview");
        assert!(app.show_markdown_preview, "the choice is kept for the next .md tab");
        app.active_tab_index = 0;
        assert!(app.preview_available() && app.show_markdown_preview);
    }

    /// A whole frame with the preview open must run and leave the buffer alone.
    #[test]
    fn test_frame_with_markdown_preview_open_keeps_the_buffer() {
        let ctx = egui::Context::default();
        let mut app = markdown_app();
        app.active_tab_mut().text_content = "# Heading\n\ntext *here*\n\n".repeat(300);
        let original = app.active_tab().text_content.clone();
        app.show_markdown_preview = true;
        // Several frames: the scroll sync needs one to observe and one to apply.
        for _ in 0..5 {
            run_frame_with_events(&ctx, Vec::new(), |ui| {
                eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
            });
        }
        assert_eq!(app.active_tab().text_content, original);
    }

    #[test]
    fn test_save_tab_restores_active_tab_index() {
        let mut app = TextEditorApp::default();
        app.open_new_tab();
        app.tabs[0].text_content = "saved text".into();
        app.active_tab_index = 1;

        // Cancelled dialog: nothing saved, active tab untouched.
        assert!(!app.save_tab_with(0, |_| None));
        assert_eq!(app.active_tab_index, 1);
        assert!(app.tabs[0].current_path.is_none());

        // Confirmed dialog: the file is written to tab 0, active tab untouched.
        let path = std::env::temp_dir().join(format!("red_save_tab_{}.rs", std::process::id()));
        assert!(app.save_tab_with(0, |_| Some(path.clone())));
        assert_eq!(app.active_tab_index, 1);
        assert_eq!(app.tabs[0].current_path.as_deref(), Some(path.as_path()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "saved text");
        assert!(!app.tabs[0].is_dirty());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_save_as_formats_by_the_new_path_language() {
        let dir = history_folder("save_as_format");
        let path = dir.join("x.json");
        let mut app = TextEditorApp::default();
        app.editor_settings.format_on_save = true;
        app.active_tab_mut().text_content = r#"{"a":1}"#.into();
        assert!(app.save_as_with(|_| Some(path.clone())));
        let expected = prettify::prettify(Language::Json, r#"{"a":1}"#).unwrap();
        assert_ne!(expected, r#"{"a":1}"#);
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(app.active_tab().active_language, Language::Json);

        // A failed write leaves the tab's language as it was.
        let mut app = TextEditorApp::default();
        let bad = dir.join("no_such_dir").join("y.json");
        assert!(!app.save_as_with(|_| Some(bad.clone())));
        assert_eq!(app.active_tab().active_language, Language::PlainText);
        let _ = fs::remove_dir_all(&dir);
    }

    fn rust_app(text: &str) -> TextEditorApp {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = text.into();
        app.active_tab_mut().language_override = Some(Language::Rust);
        app
    }

    #[test]
    fn test_code_navigation_only_for_its_languages() {
        let ctx = egui::Context::default();
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.active_tab_mut().text_content = "fn main() {}\nmain();\n".into();
        app.apply_shortcut(&ctx, ShortcutAction::GotoSymbol);
        assert!(!app.symbol_picker.visible, "plain text has no symbols");
        app.goto_definition(&ctx, Some(14));
        assert_eq!(app.editor_request.goto, None);
        app.find_references(&ctx, Some(14));
        assert!(!app.search.visible);
    }

    #[test]
    fn test_goto_symbol_lists_the_document() {
        let ctx = egui::Context::default();
        let mut app = rust_app("struct A;\n\nfn run() {}\n");
        app.goto.visible = true;
        app.apply_shortcut(&ctx, ShortcutAction::GotoSymbol);
        assert!(app.symbol_picker.visible && app.symbol_picker.focus);
        assert!(!app.goto.visible, "one bar at a time");
        let names: Vec<_> = app.symbol_picker.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["A", "run"]);
    }

    #[test]
    fn test_goto_definition_in_the_document() {
        let ctx = egui::Context::default();
        let mut app = rust_app("fn main() {\n    helper();\n}\n\nfn helper() {}\n");
        // The caret inside `helper` on line 2.
        app.goto_definition(&ctx, Some(18));
        assert_eq!(app.editor_request.goto, Some(find::line_start(&app.active_tab().text_content, 5)));
        assert!(!app.search.visible, "found without searching the folder");
    }

    #[test]
    fn test_goto_definition_without_a_folder_reports_it() {
        let ctx = egui::Context::default();
        let mut app = rust_app("fn main() {\n    missing();\n}\n");
        app.goto_definition(&ctx, Some(18));
        assert_eq!(app.editor_request.goto, None);
        let (message, is_error) = app.status_message.clone().unwrap();
        assert!(message.contains("missing") && is_error, "{message}");
    }

    #[test]
    fn test_goto_definition_opens_a_single_match_in_the_folder() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir().join(format!("red_goto_def_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.rs");
        fs::write(&other, "\npub fn helper() {}\n").unwrap();

        let mut app = rust_app("fn main() {\n    helper();\n}\n");
        app.explorer = Some(Explorer::new(dir.clone()));
        app.goto_definition(&ctx, Some(18));
        assert!(app.search.visible && app.search.query == "helper");
        for _ in 0..200 {
            if app.active_tab().current_path.as_ref() == Some(&other) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest());
            });
            output.textures_delta.clear();
        }
        assert_eq!(app.active_tab().current_path.as_ref(), Some(&other));
        assert!(!app.search.visible, "a lone definition is opened, not listed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_references_searches_whole_words() {
        let ctx = egui::Context::default();
        let mut app = rust_app("fn main() {\n    helper();\n}\n");
        app.find_references(&ctx, Some(18));
        assert!(app.search.visible);
        assert_eq!(app.search.query, "helper");
        assert!(app.search.case_sensitive && app.search.whole_word);
    }

    #[test]
    fn test_discard_on_multi_dirty_exit_only_discards_first_tab() {
        let mut app = TextEditorApp::default();
        app.tabs[0].text_content = "dirty 1".into();
        app.open_new_tab();
        app.tabs[1].text_content = "dirty 2".into();

        let ctx = egui::Context::default();
        app.trigger_exit(&ctx);
        assert_eq!(app.pending_action, Some(PendingAction::Exit));

        app.handle_modal_response(&ctx, ModalResponse::Discard);
        assert!(!app.tabs[0].is_dirty());
        assert!(app.tabs[1].is_dirty(), "second dirty tab must not be discarded yet");
        assert_eq!(app.pending_action, Some(PendingAction::Exit));
        assert!(!app.allow_close);

        app.handle_modal_response(&ctx, ModalResponse::Discard);
        assert!(!app.tabs[1].is_dirty());
        assert_eq!(app.pending_action, None);
        assert!(app.allow_close);
    }

    #[test]
    fn test_native_close_request_cancels_when_dirty() {
        let mut app = TextEditorApp::default();
        app.tabs[0].text_content = "unsaved".into();
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        let mut out = ctx.run_ui(input, |ui| {
            app.handle_close_request(ui.ctx());
        });
        out.textures_delta.clear();
        assert_eq!(app.pending_action, Some(PendingAction::Exit));
        assert!(!app.allow_close);
    }

    #[test]
    fn test_closing_first_tab_keeps_second_tab_editor_id_stable() {
        let mut app = TextEditorApp { show_welcome: false, ..Default::default() };
        app.open_new_tab();
        assert_eq!(app.tabs.len(), 2);
        let second_id_before = app.editor_id();
        app.close_tab(0);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab_index, 0);
        assert_eq!(app.editor_id(), second_id_before);
    }

    #[test]
    fn test_new_file_without_workspace_refuses_to_overwrite_existing_file() {
        let dir = folder_with_notes("new_file_no_overwrite");
        let existing = dir.join("keep.txt");
        fs::write(&existing, "important").unwrap();
        let mut app = TextEditorApp::default();

        assert!(!app.new_file_with(|_| Some(existing.clone())));
        assert_eq!(fs::read_to_string(&existing).unwrap(), "important");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_autosave_skips_unreviewed_agent_edits() {
        let dir = folder_with_notes("autosave_agent_skip");
        let file = dir.join("a.txt");
        fs::write(&file, "before").unwrap();
        let mut app = TextEditorApp::default();
        app.open_file_in_tab(file.clone());
        app.active_tab_mut().text_content = "agent edit".into();
        app.agent.edits.push(file.canonicalize().unwrap());

        assert!(!app.autosave_now());
        assert_eq!(fs::read_to_string(&file).unwrap(), "before");
        let _ = fs::remove_dir_all(&dir);
    }
}
