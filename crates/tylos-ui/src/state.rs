//! Core IDE application state, open tabs, split panes, LSP/DAP/Task/Extension state, and overlays.

use gpui_kit::component::diff::{DiffMode, DiffState};
use gpui_kit::component::input::{
    EditorState, GutterDecorationCollection, InputState, LineDecorationCollection,
    OverviewRulerDecorationCollection, TextareaState,
};
use gpui_kit::component::text::TextViewState;
use gpui_kit::{Entity, FocusHandle, ScrollHandle, Subscription};
use crate::agent_hub::{AgentHubView, DualWorkspaceModeState};
use crate::inline_edit::InlineEditSession;
use crate::lsp_bridge::EditorLineMarkers;
use crate::primitives::ToastItem;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;
use tokio::runtime::Runtime;
use tylos_ai::{CommitLanguage, CommitStyle, HardwareProfile, ManagedSidecar};
use tylos_debug::{
    DapClient, DapStackFrame, DapVariable, LaunchConfig, LoadedExtension, TaskSpec,
};
use tylos_editor::LineEnding;
use tylos_git::{BlameInfo, CommitEntry, DiffHunk, RepoState};
use tylos_lsp::LspManager;
use tylos_search::{FileEntry, SearchMatch, SymbolEntry};
use tylos_terminal::TerminalSession;
use tylos_workspace::{SessionState, TylosSettings, WorkspaceManifest, WorkspaceWatcher};

/// Active left-rail sidebar tool view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarPanel {
    Explorer,
    Search,
    SourceControl,
    Debug,
    Extensions,
}

impl SidebarPanel {
    pub fn title(self) -> &'static str {
        match self {
            Self::Explorer => "Explorer",
            Self::Search => "Search",
            Self::SourceControl => "Source Control",
            Self::Debug => "Run & Debug",
            Self::Extensions => "Extensions",
        }
    }
}

/// Active tab in the bottom dockable panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottomTab {
    Terminal,
    Jobs,
    Problems,
    Output,
    DebugConsole,
}

/// Which editor pane currently holds user focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorPane {
    Primary,
    Secondary,
}

/// Active tab inside Settings & Agent Studio modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Providers,
    Mcp,
    RulesMemory,
    Permissions,
    Automations,
}

/// Active modal overlay shown on top of the IDE workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayMode {
    None,
    QuickOpen,
    CommandPalette,
    GoToLine,
    GoToSymbol,
    WorkspaceSymbols,
    RenameSymbol,
    TerminalFolderPicker,
    Settings,
    AgentAccounts,
    ExternalHistory,
    JumpPalette,
    ResourceManager,
    FloatingDashboard,
    GitPipelines,
}

/// Interactive confirmation dialog before destructive or unsaved actions.
#[derive(Debug, Clone)]
pub enum PendingConfirm {
    CloseDirtyTab {
        tab_index: usize,
        pane: EditorPane,
    },
    CloseAppWithDirtyTabs,
    DiscardGitFile {
        repo_root: PathBuf,
        rel_path: String,
        is_untracked: bool,
    },
    ReplaceAllInWorkspace,
    OpenWorktreeInEditor {
        worktree_path: PathBuf,
    },
}

/// Target element captured on right-click context menu.
#[derive(Debug, Clone)]
pub enum ContextMenuTarget {
    ExplorerItem {
        path: PathBuf,
        is_dir: bool,
        is_root: bool,
    },
    GitRepo {
        root: PathBuf,
    },
    GitFile {
        repo_root: PathBuf,
        rel_path: String,
        staged: bool,
        untracked: bool,
    },
    EditorTab {
        tab_index: usize,
    },
}

/// Floating context menu coordinates and action target.
#[derive(Debug, Clone)]
pub struct ContextMenuState {
    pub position: gpui_kit::Point<gpui_kit::Pixels>,
    pub target: ContextMenuTarget,
}

/// Interactive filesystem confirmation/input modal for New File, New Folder, Rename, Delete.
#[derive(Debug, Clone)]
pub enum FsPromptState {
    NewFile { parent_dir: PathBuf },
    NewFolder { parent_dir: PathBuf },
    Rename { target: PathBuf, is_dir: bool },
    Delete { target: PathBuf, is_dir: bool },
}

/// An open editor or diff tab in the main editor strip.
pub enum OpenTab {
    Editor {
        id: u64,
        path: Option<PathBuf>,
        title: String,
        language: &'static str,
        line_ending: LineEnding,
        state: Entity<EditorState>,
        is_dirty: bool,
        disk_mtime: Option<SystemTime>,
        externally_modified: bool,
        git_gutter: GutterDecorationCollection,
        diag_ruler: OverviewRulerDecorationCollection,
        line_decorations: LineDecorationCollection,
        line_markers: Arc<RwLock<EditorLineMarkers>>,
        lsp_change_seq: u64,
        _sub: Subscription,
    },
    Diff {
        id: u64,
        repo_root: PathBuf,
        rel_path: String,
        staged: bool,
        is_conflict: bool,
        title: String,
        diff_state: Entity<DiffState>,
        mode: DiffMode,
        hunks: Vec<DiffHunk>,
    },
    CommitDiff {
        id: u64,
        repo_root: PathBuf,
        commit: CommitEntry,
        title: String,
        diff_state: Entity<DiffState>,
        mode: DiffMode,
    },
    Image {
        id: u64,
        path: PathBuf,
        title: String,
        dimensions: Option<(u32, u32)>,
        size_bytes: u64,
    },
}

impl OpenTab {
    pub fn id(&self) -> u64 {
        match self {
            Self::Editor { id, .. }
            | Self::Diff { id, .. }
            | Self::CommitDiff { id, .. }
            | Self::Image { id, .. } => *id,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Editor { title, .. }
            | Self::Diff { title, .. }
            | Self::CommitDiff { title, .. }
            | Self::Image { title, .. } => title,
        }
    }

    pub fn is_dirty(&self) -> bool {
        match self {
            Self::Editor { is_dirty, .. } => *is_dirty,
            Self::Diff { .. } | Self::CommitDiff { .. } | Self::Image { .. } => false,
        }
    }

    pub fn path(&self) -> Option<&PathBuf> {
        match self {
            Self::Editor { path, .. } => path.as_ref(),
            Self::Image { path, .. } => Some(path),
            _ => None,
        }
    }
}

/// Live terminal tab docked inside the bottom terminal panel.
#[derive(Clone)]
pub struct TerminalTab {
    pub id: u64,
    pub title: String,
    pub cwd: PathBuf,
    pub session: Arc<TerminalSession>,
}

/// Flattened visible row in the lazy-loaded Explorer directory tree.
#[derive(Debug, Clone)]
pub struct VisibleTreeRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub is_root: bool,
    pub is_git_repo: bool,
    pub is_expanded: bool,
}

/// A single entry in the searchable Command Palette (`Ctrl+Shift+P`).
#[derive(Debug, Clone)]
pub struct PaletteCommand {
    pub id: &'static str,
    pub title: &'static str,
    pub shortcut: &'static str,
    pub category: &'static str,
}

pub const PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        id: "open_file",
        title: "File: Open File...",
        shortcut: "Ctrl+O",
        category: "File",
    },
    PaletteCommand {
        id: "open_folder",
        title: "Workspace: Open Folder...",
        shortcut: "",
        category: "Workspace",
    },
    PaletteCommand {
        id: "open_workspace",
        title: "Workspace: Open .code-workspace / .sublime-project...",
        shortcut: "",
        category: "Workspace",
    },
    PaletteCommand {
        id: "new_file",
        title: "File: New Untitled File",
        shortcut: "Ctrl+N",
        category: "File",
    },
    PaletteCommand {
        id: "quick_open",
        title: "File: Quick Open",
        shortcut: "Ctrl+P",
        category: "File",
    },
    PaletteCommand {
        id: "save_file",
        title: "File: Save Active File",
        shortcut: "Ctrl+S",
        category: "File",
    },
    PaletteCommand {
        id: "save_as",
        title: "File: Save As...",
        shortcut: "Ctrl+Shift+S",
        category: "File",
    },
    PaletteCommand {
        id: "save_all",
        title: "File: Save All Modified Files",
        shortcut: "Ctrl+K S",
        category: "File",
    },
    PaletteCommand {
        id: "close_tab",
        title: "View: Close Active Tab",
        shortcut: "Ctrl+W",
        category: "View",
    },
    PaletteCommand {
        id: "close_all_tabs",
        title: "View: Close All Unmodified Tabs",
        shortcut: "Ctrl+K W",
        category: "View",
    },
    PaletteCommand {
        id: "next_tab",
        title: "View: Switch to Next Tab",
        shortcut: "Ctrl+Tab",
        category: "View",
    },
    PaletteCommand {
        id: "prev_tab",
        title: "View: Switch to Previous Tab",
        shortcut: "Ctrl+Shift+Tab",
        category: "View",
    },
    PaletteCommand {
        id: "go_to_line",
        title: "Go: Go to Line...",
        shortcut: "Ctrl+G",
        category: "Go",
    },
    PaletteCommand {
        id: "split_editor",
        title: "View: Toggle Split Editor Right",
        shortcut: "Ctrl+\\",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_sidebar",
        title: "View: Toggle Primary Side Bar",
        shortcut: "Ctrl+B",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_bottom_panel",
        title: "View: Toggle Bottom Panel",
        shortcut: "Ctrl+J",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_terminal",
        title: "Terminal: Toggle Integrated Terminal",
        shortcut: "Ctrl+`",
        category: "Terminal",
    },
    PaletteCommand {
        id: "toggle_jobs",
        title: "View: Toggle Agent Jobs & Dev Servers",
        shortcut: "",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_problems",
        title: "View: Toggle Problems Panel",
        shortcut: "Ctrl+Shift+M",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_output",
        title: "View: Toggle Output / Tasks Panel",
        shortcut: "Ctrl+Shift+U",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_debug_console",
        title: "View: Toggle Debug Console",
        shortcut: "Ctrl+Shift+Y",
        category: "View",
    },
    PaletteCommand {
        id: "zoom_in",
        title: "View: Zoom In UI & Editor",
        shortcut: "Ctrl+=",
        category: "View",
    },
    PaletteCommand {
        id: "zoom_out",
        title: "View: Zoom Out UI & Editor",
        shortcut: "Ctrl+-",
        category: "View",
    },
    PaletteCommand {
        id: "zoom_reset",
        title: "View: Reset UI Zoom (100%)",
        shortcut: "Ctrl+0",
        category: "View",
    },
    PaletteCommand {
        id: "editor_font_in",
        title: "Editor: Increase Font Size",
        shortcut: "",
        category: "Editor",
    },
    PaletteCommand {
        id: "editor_font_out",
        title: "Editor: Decrease Font Size",
        shortcut: "",
        category: "Editor",
    },
    PaletteCommand {
        id: "editor_font_reset",
        title: "Editor: Reset Font Size (15 px)",
        shortcut: "",
        category: "Editor",
    },
    PaletteCommand {
        id: "toggle_comment",
        title: "Edit: Toggle Line Comment",
        shortcut: "Ctrl+/",
        category: "Edit",
    },
    PaletteCommand {
        id: "delete_line",
        title: "Edit: Delete Line",
        shortcut: "Ctrl+Shift+K",
        category: "Edit",
    },
    PaletteCommand {
        id: "duplicate_line_down",
        title: "Edit: Copy Line Down",
        shortcut: "Shift+Alt+Down",
        category: "Edit",
    },
    PaletteCommand {
        id: "move_line_up",
        title: "Edit: Move Line Up",
        shortcut: "Alt+Up",
        category: "Edit",
    },
    PaletteCommand {
        id: "move_line_down",
        title: "Edit: Move Line Down",
        shortcut: "Alt+Down",
        category: "Edit",
    },
    PaletteCommand {
        id: "select_line",
        title: "Selection: Expand Line Selection",
        shortcut: "Ctrl+L",
        category: "Selection",
    },
    PaletteCommand {
        id: "add_next_occurrence",
        title: "Selection: Add Next Occurrence",
        shortcut: "Ctrl+D",
        category: "Selection",
    },
    PaletteCommand {
        id: "select_all_occurrences",
        title: "Selection: Select All Occurrences",
        shortcut: "Ctrl+Shift+L",
        category: "Selection",
    },
    PaletteCommand {
        id: "new_terminal",
        title: "Terminal: New Terminal in Active Repo",
        shortcut: "Ctrl+Shift+`",
        category: "Terminal",
    },
    PaletteCommand {
        id: "new_terminal_in_folder",
        title: "Terminal: Open Terminal in Folder / Repo...",
        shortcut: "",
        category: "Terminal",
    },
    PaletteCommand {
        id: "format_document",
        title: "Editor: Format Document (LSP)",
        shortcut: "Shift+Alt+F",
        category: "Editor",
    },
    PaletteCommand {
        id: "rename_symbol",
        title: "LSP: Rename Symbol",
        shortcut: "F2",
        category: "LSP",
    },
    PaletteCommand {
        id: "find_references",
        title: "LSP: Find All References",
        shortcut: "Shift+F12",
        category: "LSP",
    },
    PaletteCommand {
        id: "toggle_soft_wrap",
        title: "Editor: Toggle Soft Wrap",
        shortcut: "Alt+Z",
        category: "Editor",
    },
    PaletteCommand {
        id: "toggle_ignored",
        title: "Explorer: Toggle Ignored Folders (node_modules / .next)",
        shortcut: "",
        category: "Explorer",
    },
    PaletteCommand {
        id: "search_workspace",
        title: "Search: Find & Replace in Workspace",
        shortcut: "Ctrl+Shift+F",
        category: "Search",
    },
    PaletteCommand {
        id: "refresh_git",
        title: "Git: Refresh All Repositories",
        shortcut: "Ctrl+Shift+G",
        category: "Git",
    },
    PaletteCommand {
        id: "git_stage_all",
        title: "Git: Stage All Changes in Active Repo",
        shortcut: "",
        category: "Git",
    },
    PaletteCommand {
        id: "git_stash_push",
        title: "Git: Stash Working Changes",
        shortcut: "",
        category: "Git",
    },
    PaletteCommand {
        id: "git_blame_line",
        title: "Git: Show Blame for Current Line",
        shortcut: "",
        category: "Git",
    },
    PaletteCommand {
        id: "ai_generate_commit",
        title: "Git: Generate Commit Message",
        shortcut: "Ctrl+Alt+G",
        category: "Git",
    },
    PaletteCommand {
        id: "toggle_agent_hub",
        title: "AI: Toggle Mission Control / Agent Hub",
        shortcut: "Ctrl+Shift+A",
        category: "AI",
    },
    PaletteCommand {
        id: "toggle_ai_drawer",
        title: "AI: Toggle Right AI Assistant Drawer",
        shortcut: "Ctrl+Shift+I",
        category: "AI",
    },
    PaletteCommand {
        id: "inline_edit",
        title: "AI: Inline Edit Selection / Current Line",
        shortcut: "Ctrl+I",
        category: "AI",
    },
    PaletteCommand {
        id: "add_selection_to_chat",
        title: "AI: Add Selection to Agent Chat",
        shortcut: "Ctrl+Alt+L",
        category: "AI",
    },
    PaletteCommand {
        id: "open_agent_accounts",
        title: "AI: Agent Accounts & Token Quota",
        shortcut: "",
        category: "AI",
    },
    PaletteCommand {
        id: "open_external_history",
        title: "AI: Import External Chat History & Context (Antigravity, ChatGPT, Cursor...)",
        shortcut: "Ctrl+Alt+H",
        category: "AI",
    },
    PaletteCommand {
        id: "open_jump_palette",
        title: "Navigation: Universal Jump Palette (Tasks, Ports, Issues, Tabs)",
        shortcut: "Ctrl+Alt+J",
        category: "Navigation",
    },
    PaletteCommand {
        id: "open_git_pipelines",
        title: "Git: View CI/CD Pipelines & Merge Requests (GitLab / GitHub)",
        shortcut: "Ctrl+Alt+P",
        category: "Git",
    },
    PaletteCommand {
        id: "open_resource_manager",
        title: "System: Resource Manager, Dev Ports & Worktree Cleanup",
        shortcut: "Ctrl+Alt+M",
        category: "System",
    },
    PaletteCommand {
        id: "toggle_floating_dashboard",
        title: "AI: Toggle Floating Mini Agent Dashboard",
        shortcut: "Ctrl+Alt+D",
        category: "AI",
    },
    PaletteCommand {
        id: "toggle_keep_awake",
        title: "System: Toggle Keep Awake While Agents Run",
        shortcut: "",
        category: "System",
    },
    PaletteCommand {
        id: "toggle_coding_pet",
        title: "View: Toggle Status Bar Coding Pet Companion",
        shortcut: "",
        category: "View",
    },
    PaletteCommand {
        id: "toggle_inline_completions",
        title: "AI: Toggle Inline Ghost-Text Autocomplete (Tab)",
        shortcut: "",
        category: "AI",
    },
    PaletteCommand {
        id: "go_to_symbol",
        title: "Navigation: Go to Symbol in Editor",
        shortcut: "Ctrl+Shift+O",
        category: "Navigation",
    },
    PaletteCommand {
        id: "go_to_workspace_symbol",
        title: "Navigation: Go to Symbol in Workspace",
        shortcut: "Ctrl+T",
        category: "Navigation",
    },
    PaletteCommand {
        id: "toggle_diff_mode",
        title: "Git: Toggle Diff View (Unified / Split)",
        shortcut: "",
        category: "Git",
    },
    PaletteCommand {
        id: "toggle_breakpoint",
        title: "Debug: Toggle Breakpoint on Current Line",
        shortcut: "F9",
        category: "Debug",
    },
    PaletteCommand {
        id: "debug_start",
        title: "Debug: Start / Continue Debugging",
        shortcut: "F5",
        category: "Debug",
    },
    PaletteCommand {
        id: "debug_stop",
        title: "Debug: Stop Debugging",
        shortcut: "Shift+F5",
        category: "Debug",
    },
    PaletteCommand {
        id: "open_settings_file",
        title: "Preferences: Open settings.toml in Editor",
        shortcut: "",
        category: "Preferences",
    },
    PaletteCommand {
        id: "open_settings",
        title: "Preferences: Open Tylos Settings",
        shortcut: "Ctrl+,",
        category: "Preferences",
    },
];

/// A diagnostic item surfaced in the Problems bottom tab.
#[derive(Debug, Clone)]
pub struct ProblemItem {
    pub path: PathBuf,
    pub diagnostic: lsp_types::Diagnostic,
}

/// A Find References hit surfaced in the Problems/References bottom view.
#[derive(Debug, Clone)]
pub struct ReferenceHit {
    pub path: PathBuf,
    pub line: u32,
    pub col: u32,
    pub preview: String,
}

/// Primary application state entity rendered by [`crate::TylosAppView`].
/// Cached derived views for `OverlayMode::ExternalHistory` so GPUI hover/scroll
/// frames never re-group, re-filter, or re-sort hundreds of external chat sessions.
#[derive(Default)]
pub struct ExternalHistoryCache {
    pub dirty: bool,
    pub last_roots: Vec<PathBuf>,
    pub total_count: usize,
    pub ws_match_count: usize,
    pub project_groups: Vec<tylos_agent::ExternalProjectGroup>,
    pub source_counts: HashMap<tylos_agent::ExternalHistorySource, usize>,
    pub filtered: Vec<tylos_agent::ExternalChatSessionSummary>,
    pub matching_ws_ids: HashSet<String>,
}

pub struct TylosAppView {
    pub root_focus: FocusHandle,
    pub tokio_rt: Arc<Runtime>,
    pub _subscriptions: Vec<Subscription>,

    // Shell & settings
    pub active_panel: SidebarPanel,
    pub sidebar_visible: bool,
    pub overlay: OverlayMode,
    pub overlay_selected_index: usize,
    pub settings: TylosSettings,
    pub shared_settings: Arc<RwLock<TylosSettings>>,
    pub session: SessionState,
    pub status_notice: Option<(String, bool)>,
    pub notice_seq: u64,
    pub toasts: Vec<ToastItem>,
    pub overlay_scroll: ScrollHandle,
    pub cached_mono_fonts: Vec<&'static str>,
    pub closed_tabs_history: Vec<PathBuf>,
    pub explorer_focus: FocusHandle,
    pub pending_confirm: Option<PendingConfirm>,
    pub allow_window_close: bool,

    // Workspace, Watcher & Explorer
    pub workspace: Option<WorkspaceManifest>,
    pub _watcher: Option<WorkspaceWatcher>,
    pub watcher_refresh_seq: u64,
    pub expanded_dirs: HashSet<PathBuf>,
    pub dir_cache: HashMap<PathBuf, Vec<tylos_workspace::DirEntry>>,
    pub indexed_files: Vec<FileEntry>,
    pub explorer_filter_open: bool,
    pub explorer_filter_input: Entity<InputState>,
    pub explorer_filter_query: String,
    pub explorer_selected_path: Option<PathBuf>,
    pub explorer_hovered_path: Option<PathBuf>,

    // Editor, Split Panes & Diff Tabs
    pub tabs: Vec<OpenTab>,
    pub active_tab: Option<usize>,
    pub split_tab: Option<usize>,
    pub active_pane: EditorPane,
    pub next_tab_id: u64,
    pub last_line_clipboard: Option<String>,

    // Search & Replace Panel
    pub search_input: Entity<InputState>,
    pub replace_input: Entity<InputState>,
    pub search_include_input: Entity<InputState>,
    pub search_exclude_input: Entity<InputState>,
    pub search_case_sensitive: bool,
    pub search_use_regex: bool,
    pub search_whole_word: bool,
    pub search_show_filters: bool,
    pub search_results: Vec<SearchMatch>,
    pub search_collapsed_files: HashSet<PathBuf>,
    pub search_running: bool,
    pub markdown_preview_tabs: HashSet<u64>,
    pub markdown_preview_cache: HashMap<u64, (u64, Entity<TextViewState>)>,

    // Overlays Inputs
    pub quick_open_input: Entity<InputState>,
    pub quick_open_query: String,
    pub palette_input: Entity<InputState>,
    pub palette_query: String,
    pub goto_line_input: Entity<InputState>,
    pub symbol_input: Entity<InputState>,
    pub symbol_query: String,
    pub symbol_entries: Vec<SymbolEntry>,
    pub rename_input: Entity<InputState>,

    // Inline AI Edit (Ctrl+I)
    pub inline_edit: Option<InlineEditSession>,
    pub inline_edit_input: Entity<InputState>,
    pub inline_edit_seq: u64,

    // Multi-Repo Git
    pub repo_roots: Vec<PathBuf>,
    pub repos: Vec<RepoState>,
    pub selected_repo: usize,
    pub git_busy: bool,
    pub git_refreshing_bg: bool,
    pub last_git_refresh_finished: Option<std::time::Instant>,
    pub git_filter_dirty_only: bool,
    pub git_repos_expanded: bool,
    pub git_staged_expanded: bool,
    pub git_changes_expanded: bool,
    pub git_tree_view: bool,
    pub git_collapsed_dirs: HashSet<String>,
    pub git_branches_expanded: bool,
    pub git_commits_expanded: bool,
    pub git_stashes_expanded: bool,
    pub git_amend: bool,
    pub git_hovered_file: Option<(bool, String)>,
    pub branch_input: Entity<InputState>,
    pub stash_message_input: Entity<InputState>,
    pub commit_input: Entity<TextareaState>,
    pub diff_mode: DiffMode,
    pub current_blame: Option<BlameInfo>,
    pub last_blame_cursor: Option<(PathBuf, u32)>,

    // Bottom Dockable Panel (Terminal / Jobs / Problems / Output / Debug Console)
    pub terminal_focus: FocusHandle,
    pub jobs_focus: FocusHandle,
    pub selected_job_id: Option<String>,
    pub terminal_visible: bool,
    pub bottom_tab: BottomTab,
    pub terminals: Vec<TerminalTab>,
    pub active_terminal: Option<usize>,
    pub split_terminal: Option<usize>,
    pub next_terminal_id: u64,
    pub term_selection: Option<((usize, usize), (usize, usize))>,
    pub term_dragging: bool,
    pub term_cell_size: (f32, f32),
    pub term_search_open: bool,
    pub term_search_input: Entity<InputState>,
    pub term_shell_profile: String,
    /// `None` = auto-show right terminal list sidebar whenever >1 terminal is open;
    /// `Some(true/false)` = explicit user toggle.
    pub term_list_sidebar_open: Option<bool>,

    // Context Menu & Filesystem Prompts
    pub context_menu: Option<ContextMenuState>,
    pub fs_prompt: Option<FsPromptState>,
    pub fs_prompt_input: Entity<InputState>,

    // LSP Intelligence & Diagnostics
    pub lsp_manager: Arc<LspManager>,
    pub diagnostics_by_file: HashMap<PathBuf, Vec<lsp_types::Diagnostic>>,
    pub diagnostics_cache: Arc<RwLock<HashMap<PathBuf, Vec<lsp_types::Diagnostic>>>>,
    pub installed_lsp_servers: Vec<(String, String)>,
    pub active_lsp_servers: Vec<String>,
    pub problems_errors_only: bool,
    pub references_results: Vec<ReferenceHit>,

    // Tasks & Output Runner
    pub discovered_tasks: Vec<TaskSpec>,
    pub task_output_lines: Vec<String>,
    pub task_running: bool,
    pub active_task_name: Option<String>,
    pub task_stop_tx: Option<std::sync::mpsc::Sender<()>>,

    // DAP Debugger
    pub installed_dap_adapters: Vec<(String, String)>,
    pub selected_dap_adapter: usize,
    pub launch_configs: Vec<LaunchConfig>,
    pub selected_launch_config: Option<usize>,
    pub debug_program_input: Entity<InputState>,
    pub debug_args_input: Entity<InputState>,
    pub debug_console_input: Entity<InputState>,
    pub debug_watch_input: Entity<InputState>,
    pub debug_watches: Vec<(String, String)>,
    pub debug_console_lines: Vec<String>,
    pub breakpoints: HashMap<PathBuf, Vec<u32>>,
    pub dap_client: Option<Arc<DapClient>>,
    pub dap_running: bool,
    pub dap_paused_thread: Option<i64>,
    pub dap_last_thread_id: i64,
    pub dap_selected_frame_id: Option<i64>,
    pub dap_frames: Vec<DapStackFrame>,
    pub dap_variables: Vec<DapVariable>,
    pub dap_expanded_vars: HashMap<i64, Vec<DapVariable>>,
    pub dap_loading_vrefs: HashSet<i64>,
    pub active_debug_location: Option<(PathBuf, u32)>,

    // Extensions
    pub loaded_extensions: Vec<LoadedExtension>,

    // Local AI (GPU/CPU) & Multi-Agent Hub
    pub hardware: HardwareProfile,
    pub ollama_models: Vec<String>,
    pub ollama_online: bool,
    pub ai_generating: bool,
    pub ai_status: String,
    pub commit_style: CommitStyle,
    pub commit_language: CommitLanguage,
    pub sidecar: ManagedSidecar,
    pub dual_mode: DualWorkspaceModeState,
    pub agent_hub: Entity<AgentHubView>,
    pub agent_attention_count: usize,
    pub agent_running_count: usize,
    pub last_synced_active_editor_file: Option<(String, PathBuf)>,

    // Agent Accounts & Live Token Quota Dashboard (Orca-style)
    pub account_quotas: Vec<tylos_agent::AccountQuotaSnapshot>,
    pub account_quotas_loading: bool,
    pub account_quotas_last_refresh: Option<std::time::Instant>,
    pub account_modal_filter: Option<tylos_workspace::AgentAccountProvider>,
    pub account_new_provider: tylos_workspace::AgentAccountProvider,
    pub account_new_label_input: Entity<InputState>,
    pub account_new_key_input: Entity<InputState>,
    pub account_show_api_key_form: bool,
    pub account_login_active: Option<(
        tylos_workspace::AgentAccountProvider,
        String,
        Arc<std::sync::atomic::AtomicBool>,
    )>,

    // Universal External Chat History & Cross-Agent Context Browser
    pub ext_history_sessions: Vec<tylos_agent::ExternalChatSessionSummary>,
    pub ext_history_imported_files: Vec<tylos_agent::ExternalChatTranscript>,
    pub ext_history_loading: bool,
    pub ext_history_last_scan: Option<std::time::Instant>,
    pub ext_history_search_input: Entity<InputState>,
    pub ext_history_query: String,
    pub ext_history_source_filter: Option<tylos_agent::ExternalHistorySource>,
    pub ext_history_workspace_only: bool,
    pub ext_history_project_filter: Option<String>,
    pub ext_history_checked_ids: std::collections::HashSet<String>,
    pub ext_history_bulk_importing: bool,
    pub ext_history_cache: ExternalHistoryCache,
    pub ext_history_selected_id: Option<String>,
    pub ext_history_preview: Option<tylos_agent::ExternalChatTranscript>,
    pub ext_history_preview_loading: bool,
    pub ext_history_include_artifacts: bool,

    // Settings & Agent Studio Modal State (Phase 5)
    pub settings_tab: SettingsTab,
    pub studio_prov_kind: tylos_workspace::AiProviderKindSetting,
    pub studio_prov_name_input: Entity<InputState>,
    pub studio_prov_url_input: Entity<InputState>,
    pub studio_prov_model_input: Entity<InputState>,
    pub studio_prov_key_input: Entity<InputState>,
    pub studio_mcp_name_input: Entity<InputState>,
    pub studio_mcp_cmd_input: Entity<InputState>,
    pub studio_mcp_args_input: Entity<InputState>,
    pub studio_mcp_test_status: Option<(String, String, bool)>,
    pub studio_mem_scope_global: bool,
    pub studio_mem_input: Entity<InputState>,
    pub studio_perm_pattern_input: Entity<InputState>,
    pub studio_schedules: Vec<tylos_workspace::ScheduledTaskRecord>,
    pub studio_sched_name_input: Entity<InputState>,
    pub studio_sched_cron_input: Entity<InputState>,
    pub studio_sched_prompt_input: Entity<InputState>,
    pub studio_cached_root: Option<PathBuf>,
    pub studio_cached_project_mcp: Vec<tylos_workspace::McpServerConfig>,
    pub studio_cached_rules: tylos_workspace::ProjectRules,
    pub studio_cached_skills: Vec<tylos_workspace::SkillMetadata>,
    pub studio_cached_memories: Vec<(String, PathBuf, String)>,
    pub studio_cached_hooks: Vec<tylos_workspace::HookDefinition>,
    pub shell_integration_status: tylos_workspace::WindowsContextMenuStatus,
    pub desktop_app_status: tylos_workspace::WindowsDesktopAppStatus,
    pub update_checking: bool,
    pub update_check_state: Option<Result<tylos_workspace::UpdateCheckResult, String>>,

    // Orca-inspired Universal Jump, Resource Manager, CLI Updater, FTS5 Search, Git Graph/CI & CSV Viewer
    pub jump_palette_input: Entity<InputState>,
    pub jump_palette_query: String,
    pub jump_palette_filter: u8,
    pub github_issues: Vec<tylos_git::GithubIssueItem>,
    pub github_issues_loading: bool,
    pub github_issues_error: Option<String>,
    pub resource_tab: u8,
    pub resource_snapshot: tylos_agent::ResourceSnapshot,
    pub resource_loading: bool,
    pub cleanup_candidates: Vec<tylos_git::WorktreeCleanupCandidate>,
    pub cleanup_loading: bool,
    pub sparse_preset_name_input: Entity<InputState>,
    pub sparse_preset_dirs_input: Entity<InputState>,
    pub cli_versions: Vec<tylos_agent::AgentCliVersionInfo>,
    pub cli_versions_loading: bool,
    pub cli_updating_id: Option<String>,
    pub ext_history_fts_mode: bool,
    pub ext_history_fts_hits: Vec<tylos_agent::SessionSearchHit>,
    pub ext_history_fts_stats: tylos_agent::SessionSearchStats,
    pub ext_history_fts_indexing: bool,
    pub git_graph_open: bool,
    pub git_graph_commits: Vec<tylos_git::GraphCommit>,
    pub git_conflicts: Vec<tylos_git::ConflictEntry>,
    pub git_in_progress_op: Option<&'static str>,
    pub git_error_banner: Option<(PathBuf, tylos_git::GitFriendlyError)>,
    pub git_error_details_open: bool,
    pub pr_checks_report: Option<tylos_git::PrChecksReport>,
    pub pr_checks_loading: bool,
    pub git_issues_expanded: bool,
    pub csv_table_tabs: HashSet<u64>,
    pub csv_page_by_tab: HashMap<u64, usize>,
    pub coding_pet_tick: usize,
    pub active_feature_tip_index: usize,

    // Native GitLab & GitHub CI/CD Pipelines & Merge Requests Viewer
    pub pipelines_snapshot: Option<tylos_git::ForgePipelinesSnapshot>,
    pub pipelines_loading: bool,
    pub pipelines_stages_loading: bool,
    pub pipelines_error: Option<String>,
    pub pipelines_selected_id: Option<u64>,
    pub pipelines_selected_job_id: Option<u64>,
    pub pipelines_job_log: Option<String>,
    pub pipelines_job_log_loading: bool,
    pub pipelines_branch_only: bool,
    pub pipelines_log_errors_only: bool,
    pub pipeline_token_panel_open: bool,
    pub pipeline_token_insecure_http: bool,
    pub pipeline_token_input: Entity<InputState>,
    pub pipelines_last_notified: Option<(u64, tylos_git::PipelineStatus)>,
}
