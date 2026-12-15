//! Global IDE actions and VS Code-aligned keyboard shortcuts for Tylos.

use gpui_kit::component::input::{GoToDefinition, Redo, ShowCompletions, ShowHover, ToggleCodeActions};
use gpui_kit::{App, KeyBinding, actions};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

actions!(
    tylos,
    [
        // File & Tabs
        NewFile,
        OpenFile,
        SaveFile,
        SaveAs,
        SaveAll,
        CloseTab,
        CloseAllTabs,
        ReopenClosedTab,
        NextTab,
        PrevTab,
        // Navigation & View
        QuickOpen,
        CommandPalette,
        GoToLine,
        SplitEditor,
        ToggleSidebar,
        ToggleBottomPanel,
        ToggleTerminal,
        NewTerminal,
        ToggleProblems,
        ToggleOutput,
        ToggleDebugConsole,
        ToggleSoftWrap,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        // Sidebar Panels
        FocusExplorer,
        FocusSearch,
        FocusReplace,
        FocusGit,
        FocusDebug,
        FocusExtensions,
        // Git / AI & Agent Hub
        GenerateAiCommit,
        ToggleAgentHub,
        ToggleAiDrawer,
        OpenExternalHistory,
        OpenJumpPalette,
        OpenResourceManager,
        ToggleFloatingDashboard,
        OpenGitPipelines,
        InlineEdit,
        AddSelectionToChat,
        ExplainSelection,
        RefactorSelection,
        WriteTestsForSelection,
        // LSP, Symbols & Code Actions
        GoToSymbol,
        GoToWorkspaceSymbol,
        FormatDocument,
        RenameSymbol,
        FindReferences,
        // VS Code Editor Line & Multi-Cursor Operations
        EditorCopyLineOrSelection,
        EditorCutLineOrSelection,
        EditorPasteSmart,
        EditorDeleteLine,
        EditorDuplicateLineDown,
        EditorDuplicateLineUp,
        EditorMoveLineUp,
        EditorMoveLineDown,
        EditorToggleLineComment,
        EditorInsertLineBelow,
        EditorInsertLineAbove,
        EditorSelectLine,
        EditorAddNextOccurrence,
        EditorSelectAllOccurrences,
        // Debug
        ToggleBreakpoint,
        DebugStartContinue,
        DebugStepOver,
        DebugStepInto,
        DebugStepOut,
        DebugStop,
        // App
        OpenSettings,
        DismissOverlay,
        // Integrated Terminal / PTY direct keys (take precedence over Root focus-tab/copy/escape)
        TerminalTabKey,
        TerminalBackTabKey,
        TerminalInterruptOrCopy,
        TerminalEscapeKey,
        TerminalPrevPane,
        TerminalNextPane,
    ]
);

fn intern_key_str(s: String) -> &'static str {
    static POOL: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = pool.lock() {
        if let Some(&existing) = guard.get(s.as_str()) {
            return existing;
        }
        let leaked: &'static str = Box::leak(s.into_boxed_str());
        guard.insert(leaked);
        return leaked;
    }
    Box::leak(s.into_boxed_str())
}

fn platform_shortcut(spec: &'static str) -> &'static str {
    #[cfg(target_os = "macos")]
    {
        // Map primary Ctrl shortcuts to macOS Cmd, while preserving Unix/terminal ctrl-tab / ctrl-`.
        if matches!(
            spec,
            "ctrl-tab" | "ctrl-shift-tab" | "ctrl-`" | "ctrl-shift-`" | "ctrl-space"
        ) {
            return spec;
        }
        if spec.contains("ctrl-") {
            return intern_key_str(spec.replace("ctrl-", "cmd-"));
        }
        spec
    }
    #[cfg(not(target_os = "macos"))]
    {
        spec
    }
}

fn key_for(
    custom: &HashMap<String, String>,
    id: &str,
    default: &'static str,
) -> &'static str {
    match custom.get(id) {
        Some(s) if !s.trim().is_empty() => intern_key_str(s.trim().to_string()),
        _ => platform_shortcut(default),
    }
}

/// Registers Tylos global and VS Code-style editor keyboard shortcuts, honoring user/extension overrides
/// and mapping primary shortcuts to `Cmd` on macOS (`Ctrl` on Windows/Linux).
pub fn register_keybindings_with_overrides(
    cx: &mut App,
    custom: &HashMap<String, String>,
) {
    cx.bind_keys([
        // ---------------------------------------------------------------------
        // File & Tab Management (VS Code standard)
        // ---------------------------------------------------------------------
        KeyBinding::new(key_for(custom, "new_file", "ctrl-n"), NewFile, None),
        KeyBinding::new(key_for(custom, "open_file", "ctrl-o"), OpenFile, None),
        KeyBinding::new(key_for(custom, "save_file", "ctrl-s"), SaveFile, None),
        KeyBinding::new(key_for(custom, "save_as", "ctrl-shift-s"), SaveAs, None),
        KeyBinding::new(key_for(custom, "save_all", "ctrl-k s"), SaveAll, None),
        KeyBinding::new(platform_shortcut("ctrl-alt-s"), SaveAll, None),
        KeyBinding::new(key_for(custom, "close_tab", "ctrl-w"), CloseTab, None),
        KeyBinding::new("ctrl-f4", CloseTab, None),
        KeyBinding::new(key_for(custom, "close_all_tabs", "ctrl-k w"), CloseAllTabs, None),
        KeyBinding::new(key_for(custom, "reopen_closed_tab", "ctrl-shift-t"), ReopenClosedTab, None),
        KeyBinding::new(key_for(custom, "next_tab", "ctrl-tab"), NextTab, None),
        KeyBinding::new("ctrl-pagedown", NextTab, None),
        KeyBinding::new(key_for(custom, "prev_tab", "ctrl-shift-tab"), PrevTab, None),
        KeyBinding::new("ctrl-pageup", PrevTab, None),

        // ---------------------------------------------------------------------
        // Navigation, Panels & Zoom (VS Code standard)
        // ---------------------------------------------------------------------
        KeyBinding::new(key_for(custom, "quick_open", "ctrl-p"), QuickOpen, None),
        KeyBinding::new(
            key_for(custom, "command_palette", "ctrl-shift-p"),
            CommandPalette,
            None,
        ),
        KeyBinding::new("f1", CommandPalette, None),
        KeyBinding::new(key_for(custom, "go_to_line", "ctrl-g"), GoToLine, None),
        KeyBinding::new(key_for(custom, "split_editor", "ctrl-\\"), SplitEditor, None),
        KeyBinding::new(key_for(custom, "toggle_sidebar", "ctrl-b"), ToggleSidebar, None),
        KeyBinding::new(key_for(custom, "toggle_bottom_panel", "ctrl-j"), ToggleBottomPanel, None),
        KeyBinding::new(key_for(custom, "toggle_terminal", "ctrl-`"), ToggleTerminal, None),
        KeyBinding::new(
            key_for(custom, "new_terminal", "ctrl-shift-`"),
            NewTerminal,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "toggle_problems", "ctrl-shift-m"),
            ToggleProblems,
            None,
        ),
        KeyBinding::new(key_for(custom, "toggle_output", "ctrl-shift-u"), ToggleOutput, None),
        KeyBinding::new(
            key_for(custom, "toggle_debug_console", "ctrl-shift-y"),
            ToggleDebugConsole,
            None,
        ),
        KeyBinding::new(key_for(custom, "toggle_soft_wrap", "alt-z"), ToggleSoftWrap, None),
        KeyBinding::new(key_for(custom, "zoom_in", "ctrl-="), ZoomIn, None),
        KeyBinding::new(platform_shortcut("ctrl-+"), ZoomIn, None),
        KeyBinding::new(platform_shortcut("ctrl-shift-="), ZoomIn, None),
        KeyBinding::new(key_for(custom, "zoom_out", "ctrl--"), ZoomOut, None),
        KeyBinding::new(key_for(custom, "zoom_reset", "ctrl-0"), ZoomReset, None),

        // Sidebar Views
        KeyBinding::new(key_for(custom, "focus_explorer", "ctrl-shift-e"), FocusExplorer, None),
        KeyBinding::new(key_for(custom, "focus_search", "ctrl-shift-f"), FocusSearch, None),
        KeyBinding::new(key_for(custom, "focus_replace", "ctrl-shift-h"), FocusReplace, None),
        KeyBinding::new(key_for(custom, "focus_git", "ctrl-shift-g"), FocusGit, None),
        KeyBinding::new(key_for(custom, "focus_debug", "ctrl-shift-d"), FocusDebug, None),
        KeyBinding::new(key_for(custom, "focus_extensions", "ctrl-shift-x"), FocusExtensions, None),
        KeyBinding::new(
            key_for(custom, "generate_ai_commit", "ctrl-alt-g"),
            GenerateAiCommit,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "toggle_agent_hub", "ctrl-shift-a"),
            ToggleAgentHub,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "toggle_ai_drawer", "ctrl-shift-i"),
            ToggleAiDrawer,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "open_external_history", "ctrl-alt-h"),
            OpenExternalHistory,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "open_jump_palette", "ctrl-alt-j"),
            OpenJumpPalette,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "open_resource_manager", "ctrl-alt-m"),
            OpenResourceManager,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "toggle_floating_dashboard", "ctrl-alt-d"),
            ToggleFloatingDashboard,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "open_git_pipelines", "ctrl-alt-p"),
            OpenGitPipelines,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "inline_edit", "ctrl-i"),
            InlineEdit,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "add_selection_to_chat", "ctrl-alt-l"),
            AddSelectionToChat,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "go_to_symbol", "ctrl-shift-o"),
            GoToSymbol,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "go_to_workspace_symbol", "ctrl-t"),
            GoToWorkspaceSymbol,
            None,
        ),

        // ---------------------------------------------------------------------
        // Code Editor VS Code Line & Multi-Cursor Shortcuts (`Input && mode == editor`)
        // ---------------------------------------------------------------------
        KeyBinding::new(
            key_for(custom, "copy_line_or_selection", "ctrl-c"),
            EditorCopyLineOrSelection,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "cut_line_or_selection", "ctrl-x"),
            EditorCutLineOrSelection,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "paste_smart", "ctrl-v"),
            EditorPasteSmart,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "delete_line", "ctrl-shift-k"),
            EditorDeleteLine,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "duplicate_line_down", "shift-alt-down"),
            EditorDuplicateLineDown,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "duplicate_line_up", "shift-alt-up"),
            EditorDuplicateLineUp,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "move_line_up", "alt-up"),
            EditorMoveLineUp,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "move_line_down", "alt-down"),
            EditorMoveLineDown,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "toggle_line_comment", "ctrl-/"),
            EditorToggleLineComment,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "insert_line_below", "ctrl-enter"),
            EditorInsertLineBelow,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "insert_line_above", "ctrl-shift-enter"),
            EditorInsertLineAbove,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "select_line", "ctrl-l"),
            EditorSelectLine,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "add_next_occurrence", "ctrl-d"),
            EditorAddNextOccurrence,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "select_all_occurrences", "ctrl-shift-l"),
            EditorSelectAllOccurrences,
            Some("Input && mode == editor"),
        ),
        // VS Code Redo alias (Ctrl+Shift+Z / Cmd+Shift+Z alongside Ctrl+Y)
        KeyBinding::new(platform_shortcut("ctrl-shift-z"), Redo, Some("Input")),

        // ---------------------------------------------------------------------
        // LSP & Formatting
        // ---------------------------------------------------------------------
        KeyBinding::new(
            key_for(custom, "format_document", "shift-alt-f"),
            FormatDocument,
            None,
        ),
        KeyBinding::new(key_for(custom, "rename_symbol", "f2"), RenameSymbol, None),
        KeyBinding::new(
            key_for(custom, "find_references", "shift-f12"),
            FindReferences,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "go_to_definition", "f12"),
            GoToDefinition,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "show_hover", "ctrl-k ctrl-i"),
            ShowHover,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "show_completions", "ctrl-space"),
            ShowCompletions,
            Some("Input && mode == editor"),
        ),
        KeyBinding::new(
            key_for(custom, "code_actions", "ctrl-."),
            ToggleCodeActions,
            Some("Input && mode == editor"),
        ),

        // ---------------------------------------------------------------------
        // Debugger & Settings
        // ---------------------------------------------------------------------
        KeyBinding::new(
            key_for(custom, "toggle_breakpoint", "f9"),
            ToggleBreakpoint,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "debug_start_continue", "f5"),
            DebugStartContinue,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "debug_step_over", "f10"),
            DebugStepOver,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "debug_step_into", "f11"),
            DebugStepInto,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "debug_step_out", "shift-f11"),
            DebugStepOut,
            None,
        ),
        KeyBinding::new(
            key_for(custom, "debug_stop", "shift-f5"),
            DebugStop,
            None,
        ),
        KeyBinding::new(key_for(custom, "open_settings", "ctrl-,"), OpenSettings, None),
        KeyBinding::new("escape", DismissOverlay, None),

        // ---------------------------------------------------------------------
        // Integrated Terminal / PTY Direct Key Bindings (context = "Terminal")
        // Override Root's Tab/Shift-Tab focus traversal, Ctrl+C Copy, Escape,
        // and Ctrl+PageUp/PageDown editor tab cycling whenever a terminal has focus.
        // ---------------------------------------------------------------------
        KeyBinding::new("tab", TerminalTabKey, Some("Terminal")),
        KeyBinding::new("shift-tab", TerminalBackTabKey, Some("Terminal")),
        KeyBinding::new("ctrl-c", TerminalInterruptOrCopy, Some("Terminal")),
        KeyBinding::new("escape", TerminalEscapeKey, Some("Terminal")),
        KeyBinding::new("ctrl-pageup", TerminalPrevPane, Some("Terminal")),
        KeyBinding::new("ctrl-pagedown", TerminalNextPane, Some("Terminal")),
    ]);
}

/// Registers default Tylos global keyboard shortcuts on the GPUI `App`.
pub fn register_keybindings(cx: &mut App) {
    register_keybindings_with_overrides(cx, &HashMap::new());
}
