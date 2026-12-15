//! Tylos GPU-accelerated IDE UI shell, controllers, and interactive workflows.

pub mod accounts_modal;
pub mod actions;
pub mod agent_chat;
pub mod agent_hub;
pub mod agent_inbox;
pub mod agent_review;
pub mod bottom_panel;
pub mod debug_panel;
pub mod explorer;
pub mod extensions_panel;
pub mod git_panel;
pub mod history_modal;
pub mod ide_controllers;
pub mod inline_edit;
pub mod lsp_bridge;
pub mod orca_modals;
pub mod overlays;
pub mod pipelines_modal;
pub mod primitives;
pub mod search_panel;
pub mod state;
pub mod terminal_panel;
pub mod theme;
pub mod vscode_editing;

pub use actions::{register_keybindings, register_keybindings_with_overrides};
pub use state::{BottomTab, EditorPane, OpenTab, OverlayMode, PendingConfirm, SidebarPanel, TylosAppView};
pub use theme::{apply_obsidian_theme, apply_theme, apply_theme_and_typography, apply_typography};

use crate::actions::*;
use crate::agent_hub::{AgentHubView, DualWorkspaceModeState};
use crate::lsp_bridge::{
    EditorLineMarkers, LspDocumentContext, TylosLineDecorationProvider,
    apply_diagnostics_to_editor, attach_lsp_providers, build_diag_overview_decorations,
    resolve_workspace_root_for_file,
};
use crate::theme::*;
use futures_channel::mpsc;
use futures_util::StreamExt as _;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{Diff, DiffFile, DiffMode, DiffState};
use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, InputState, ShowDocumentHandler, TabSize, TextareaState,
    default_context_menu,
};
use gpui_kit::component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{Icon, Sizable as _, TitleBar, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window, div,
    prelude::FluentBuilder as _, px, rems,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::runtime::Builder as TokioBuilder;
use tylos_ai::{
    AiCommitRequest, AiStreamEvent, CommitLanguage, CommitStyle, ManagedSidecar, detect_hardware,
    generate_commit_streaming, probe_ollama, unload_ollama_model,
};
use tylos_debug::detect_installed_adapters;
use tylos_editor::{detect_language, file_mtime, load_text_file, save_text_file};
use tylos_git::{
    CommitEntry, GitActionErrorKind, checkout_branch, classify_git_error, collect_diff_for_ai,
    commit as git_commit, commit_amend, create_branch, discard_file, discover_repos,
    fetch as git_fetch, get_commit_diff, get_file_diff, inspect_repos_parallel, pull as git_pull,
    pull_rebase as git_pull_rebase, push as git_push, push_set_upstream as git_push_set_upstream,
    revert_hunk, stage_all, stage_file, stage_hunk, stash_pull_and_pop as git_stash_pull_and_pop,
    sync_branch as git_sync_branch, unstage_all, unstage_file, unstage_hunk,
};
use tylos_lsp::{LspManager, uri_to_path};
use tylos_search::{SearchOptions, index_workspace_files, search_workspace};
use tylos_workspace::{
    WorkspaceManifest, load_session, load_settings, save_session, save_settings,
    tylos_config_dir,
};

impl TylosAppView {
    /// Initializes the full Tylos IDE view, restoring settings/session, LSP, Tasks, Extensions, and AI status.
    pub fn new(
        initial_workspace: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tokio_rt = Arc::new(
            TokioBuilder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );

        let settings = load_settings();
        let session = load_session();
        let hardware = detect_hardware();
        let (lsp_manager, diag_rx) = LspManager::new(&settings.lsp_servers, &[]);

        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search in workspace (Enter)...")
        });
        let replace_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Replace with...")
        });
        let search_include_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Files to include (e.g. *.rs, src/**)")
        });
        let search_exclude_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Files to exclude (e.g. *.lock, dist/**)")
        });
        let quick_open_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Type file name or path...")
        });
        let palette_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Type a command...")
        });
        let goto_line_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Line[:Column], e.g. 42 or 42:10")
        });
        let symbol_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter symbols by name...")
        });
        let inline_edit_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Describe the edit (e.g., add error handling, refactor to async)...")
        });
        let rename_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("New symbol name...")
        });
        let branch_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("New branch name...")
        });
        let stash_message_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Stash message (optional)...")
        });
        let fs_prompt_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Enter name...")
        });
        let debug_program_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Program / script path to debug...")
        });
        let debug_args_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Program arguments (optional)...")
        });
        let debug_console_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Evaluate expression in paused frame...")
        });
        let explorer_filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter files & folders...")
        });
        let commit_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .placeholder("Message (Ctrl+Enter to commit)")
        });
        let account_new_label_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Nickname (optional, e.g. Work, Personal #2)...")
        });
        let account_new_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste API key (encrypted with Windows DPAPI)...")
        });
        let ext_history_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search conversations by title, workspace, branch, model...")
        });
        let studio_prov_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Name (e.g. OpenAI, Claude, OpenRouter)...")
        });
        let studio_prov_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Base URL (optional, defaults by provider)...")
        });
        let studio_prov_model_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Model ID (e.g. gpt-4.1, claude-sonnet-4-5)...")
        });
        let studio_prov_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("API Key (encrypted via DPAPI)...")
        });
        let studio_mcp_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Server name (e.g. filesystem, postgres)...")
        });
        let studio_mcp_cmd_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command or http(s):// URL (e.g. npx)...")
        });
        let studio_mcp_args_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Args space-separated (e.g. -y @modelcontextprotocol/server)...")
        });
        let studio_mem_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Add a persistent rule/fact to MEMORY.md...")
        });
        let studio_perm_pattern_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command pattern (e.g. cargo test*, npm run*)...")
        });
        let studio_sched_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Automation name (e.g. Nightly Audit)...")
        });
        let studio_sched_cron_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Cron UTC (e.g. 0 9 * * 1-5) or */30 * * * *")
        });
        let studio_sched_prompt_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Prompt to execute on schedule...")
        });
        let term_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Find in terminal output...")
        });
        let debug_watch_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Watch expression (e.g. req.id)...")
        });
        let jump_palette_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Jump to Agent Task, Dev Port, GitHub Issue, or Open Tab...")
        });
        let sparse_preset_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Preset name (e.g. Frontend Only)...")
        });
        let sparse_preset_dirs_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Comma-separated folders (e.g. apps/web, packages/ui)")
        });
        let pipeline_token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste Personal Access Token (glpat-... or ghp_...) and press Enter...")
        });

        let sub_explorer_filter = cx.subscribe_in(
            &explorer_filter_input,
            window,
            |this, entity, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.explorer_filter_query = entity.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let sub_commit = cx.subscribe_in(
            &commit_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary: true, .. } = ev {
                    this.commit_selected_repo(false, window, cx);
                }
            },
        );
        let sub_search = cx.subscribe_in(
            &search_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.run_project_search(window, cx);
                }
            },
        );
        let sub_inc = cx.subscribe_in(
            &search_include_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.run_project_search(window, cx);
                }
            },
        );
        let sub_exc = cx.subscribe_in(
            &search_exclude_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.run_project_search(window, cx);
                }
            },
        );
        let sub_qo = cx.subscribe_in(
            &quick_open_input,
            window,
            |this, entity, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.quick_open_query = entity.read(cx).value().to_string();
                    this.overlay_selected_index = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.activate_selected_overlay_item(window, cx);
                }
                _ => {}
            },
        );
        let sub_pal = cx.subscribe_in(
            &palette_input,
            window,
            |this, entity, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.palette_query = entity.read(cx).value().to_string();
                    this.overlay_selected_index = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.activate_selected_overlay_item(window, cx);
                }
                _ => {}
            },
        );
        let sub_goto = cx.subscribe_in(
            &goto_line_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_goto_line(window, cx);
                }
            },
        );
        let sub_symbol = cx.subscribe_in(
            &symbol_input,
            window,
            |this, entity, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.symbol_query = entity.read(cx).value().to_string();
                    this.overlay_selected_index = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.activate_selected_overlay_item(window, cx);
                }
                _ => {}
            },
        );
        let sub_inline_edit = cx.subscribe_in(
            &inline_edit_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.run_inline_edit(window, cx);
                }
            },
        );
        let sub_rename = cx.subscribe_in(
            &rename_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_rename_symbol(window, cx);
                }
            },
        );
        let sub_fs = cx.subscribe_in(
            &fs_prompt_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_fs_prompt(window, cx);
                }
            },
        );
        let sub_dbg_repl = cx.subscribe_in(
            &debug_console_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.evaluate_debug_console_expr(window, cx);
                }
            },
        );
        let sub_dbg_watch = cx.subscribe_in(
            &debug_watch_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.debug_add_watch(window, cx);
                }
            },
        );
        let sub_term_search = cx.subscribe_in(
            &term_search_input,
            window,
            |_this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let sub_ext_hist_search = cx.subscribe_in(
            &ext_history_search_input,
            window,
            |this, entity, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    this.ext_history_query = entity.read(cx).value().to_string();
                    this.ext_history_cache.dirty = true;
                    if this.ext_history_fts_mode {
                        this.run_external_history_fts_search(cx);
                    }
                    cx.notify();
                }
            },
        );
        let sub_jump_palette = cx.subscribe_in(
            &jump_palette_input,
            window,
            |this, entity, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    this.jump_palette_query = entity.read(cx).value().to_string();
                    this.overlay_selected_index = 0;
                    cx.notify();
                }
            },
        );
        let sub_pipeline_token = cx.subscribe_in(
            &pipeline_token_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.save_pipeline_forge_token(window, cx);
                }
            },
        );

        let commit_style = CommitStyle::from(settings.commit_style);
        let commit_language = CommitLanguage::from(settings.commit_language);
        tylos_ai::set_default_reasoning_effort(&settings.reasoning_effort);
        let shared_settings = Arc::new(RwLock::new(settings.clone()));
        let installed_dap_adapters = detect_installed_adapters();
        let diagnostics_cache = Arc::new(RwLock::new(HashMap::new()));
        let sidecar = ManagedSidecar::default();
        let dual_mode = DualWorkspaceModeState::new(settings.workspace_mode_agent_hub);
        let agent_hub = cx.new(|cx| {
            AgentHubView::new(
                Arc::clone(&tokio_rt),
                settings.clone(),
                hardware.clone(),
                sidecar.clone(),
                Arc::clone(&lsp_manager),
                Arc::clone(&diagnostics_cache),
                window,
                cx,
            )
        });

        let mut view = Self {
            root_focus: cx.focus_handle(),
            tokio_rt,
            _subscriptions: vec![
                sub_search,
                sub_inc,
                sub_exc,
                sub_qo,
                sub_pal,
                sub_goto,
                sub_symbol,
                sub_inline_edit,
                sub_rename,
                sub_fs,
                sub_dbg_repl,
                sub_dbg_watch,
                sub_term_search,
                sub_ext_hist_search,
                sub_jump_palette,
                sub_pipeline_token,
                sub_explorer_filter,
                sub_commit,
            ],
            active_panel: SidebarPanel::Explorer,
            sidebar_visible: true,
            overlay: OverlayMode::None,
            overlay_selected_index: 0,
            settings,
            shared_settings,
            session: session.clone(),
            status_notice: None,
            notice_seq: 0,
            toasts: Vec::new(),
            overlay_scroll: gpui_kit::ScrollHandle::new(),
            cached_mono_fonts: available_mono_fonts(cx),
            closed_tabs_history: Vec::new(),
            explorer_focus: cx.focus_handle(),
            pending_confirm: None,
            allow_window_close: false,
            workspace: None,
            _watcher: None,
            watcher_refresh_seq: 0,
            expanded_dirs: HashSet::new(),
            dir_cache: HashMap::new(),
            indexed_files: Vec::new(),
            explorer_filter_open: false,
            explorer_filter_input,
            explorer_filter_query: String::new(),
            explorer_selected_path: None,
            explorer_hovered_path: None,
            tabs: Vec::new(),
            active_tab: None,
            split_tab: None,
            active_pane: EditorPane::Primary,
            next_tab_id: 1,
            last_line_clipboard: None,
            search_input,
            replace_input,
            search_include_input,
            search_exclude_input,
            search_case_sensitive: false,
            search_use_regex: false,
            search_whole_word: false,
            search_show_filters: false,
            search_results: Vec::new(),
            search_collapsed_files: HashSet::new(),
            search_running: false,
            markdown_preview_tabs: HashSet::new(),
            markdown_preview_cache: HashMap::new(),
            quick_open_input,
            quick_open_query: String::new(),
            palette_input,
            palette_query: String::new(),
            goto_line_input,
            symbol_input,
            symbol_query: String::new(),
            symbol_entries: Vec::new(),
            rename_input,
            inline_edit: None,
            inline_edit_input,
            inline_edit_seq: 0,
            repo_roots: Vec::new(),
            repos: Vec::new(),
            selected_repo: 0,
            git_busy: false,
            git_refreshing_bg: false,
            last_git_refresh_finished: None,
            git_filter_dirty_only: true,
            git_repos_expanded: true,
            git_staged_expanded: true,
            git_changes_expanded: true,
            git_tree_view: true,
            git_collapsed_dirs: HashSet::new(),
            git_branches_expanded: false,
            git_commits_expanded: false,
            git_stashes_expanded: false,
            git_amend: false,
            git_hovered_file: None,
            branch_input,
            stash_message_input,
            commit_input,
            diff_mode: DiffMode::Unified,
            current_blame: None,
            last_blame_cursor: None,
            terminal_focus: cx.focus_handle(),
            jobs_focus: cx.focus_handle(),
            selected_job_id: None,
            terminal_visible: false,
            bottom_tab: BottomTab::Terminal,
            terminals: Vec::new(),
            active_terminal: None,
            split_terminal: None,
            next_terminal_id: 1,
            term_selection: None,
            term_dragging: false,
            term_cell_size: (7.35, 18.0),
            term_search_open: false,
            term_search_input,
            term_shell_profile: "default".to_string(),
            term_list_sidebar_open: None,
            context_menu: None,
            fs_prompt: None,
            fs_prompt_input,
            lsp_manager,
            diagnostics_by_file: HashMap::new(),
            diagnostics_cache,
            installed_lsp_servers: Vec::new(),
            active_lsp_servers: Vec::new(),
            problems_errors_only: false,
            references_results: Vec::new(),
            discovered_tasks: Vec::new(),
            task_output_lines: Vec::new(),
            task_running: false,
            active_task_name: None,
            task_stop_tx: None,
            installed_dap_adapters,
            selected_dap_adapter: 0,
            launch_configs: Vec::new(),
            selected_launch_config: None,
            debug_program_input,
            debug_args_input,
            debug_console_input,
            debug_watch_input,
            debug_watches: Vec::new(),
            debug_console_lines: Vec::new(),
            breakpoints: HashMap::new(),
            dap_client: None,
            dap_running: false,
            dap_paused_thread: None,
            dap_last_thread_id: 1,
            dap_selected_frame_id: None,
            dap_frames: Vec::new(),
            dap_variables: Vec::new(),
            dap_expanded_vars: HashMap::new(),
            dap_loading_vrefs: HashSet::new(),
            active_debug_location: None,
            loaded_extensions: Vec::new(),
            hardware,
            ollama_models: Vec::new(),
            ollama_online: false,
            ai_generating: false,
            ai_status: "Ready".to_string(),
            commit_style,
            commit_language,
            sidecar,
            dual_mode,
            agent_hub,
            agent_attention_count: 0,
            agent_running_count: 0,
            last_synced_active_editor_file: None,
            account_quotas: Vec::new(),
            account_quotas_loading: false,
            account_quotas_last_refresh: None,
            account_modal_filter: None,
            account_new_provider: tylos_workspace::AgentAccountProvider::Codex,
            account_new_label_input,
            account_new_key_input,
            account_show_api_key_form: false,
            account_login_active: None,
            ext_history_sessions: Vec::new(),
            ext_history_imported_files: Vec::new(),
            ext_history_loading: false,
            ext_history_last_scan: None,
            ext_history_search_input,
            ext_history_query: String::new(),
            ext_history_source_filter: None,
            ext_history_workspace_only: true,
            ext_history_project_filter: None,
            ext_history_checked_ids: std::collections::HashSet::new(),
            ext_history_bulk_importing: false,
            ext_history_cache: crate::state::ExternalHistoryCache {
                dirty: true,
                ..Default::default()
            },
            ext_history_selected_id: None,
            ext_history_preview: None,
            ext_history_preview_loading: false,
            ext_history_include_artifacts: true,
            settings_tab: crate::state::SettingsTab::General,
            studio_prov_kind: tylos_workspace::AiProviderKindSetting::OpenAi,
            studio_prov_name_input,
            studio_prov_url_input,
            studio_prov_model_input,
            studio_prov_key_input,
            studio_mcp_name_input,
            studio_mcp_cmd_input,
            studio_mcp_args_input,
            studio_mcp_test_status: None,
            studio_mem_scope_global: false,
            studio_mem_input,
            studio_perm_pattern_input,
            studio_schedules: Vec::new(),
            studio_sched_name_input,
            studio_sched_cron_input,
            studio_sched_prompt_input,
            studio_cached_root: None,
            studio_cached_project_mcp: Vec::new(),
            studio_cached_rules: tylos_workspace::ProjectRules::default(),
            studio_cached_skills: Vec::new(),
            studio_cached_memories: Vec::new(),
            studio_cached_hooks: Vec::new(),
            shell_integration_status: tylos_workspace::windows_context_menu_status(),
            desktop_app_status: tylos_workspace::windows_desktop_app_status(),
            update_checking: false,
            update_check_state: None,
            jump_palette_input,
            jump_palette_query: String::new(),
            jump_palette_filter: 0,
            github_issues: Vec::new(),
            github_issues_loading: false,
            github_issues_error: None,
            resource_tab: 0,
            resource_snapshot: tylos_agent::ResourceSnapshot::default(),
            resource_loading: false,
            cleanup_candidates: Vec::new(),
            cleanup_loading: false,
            sparse_preset_name_input,
            sparse_preset_dirs_input,
            cli_versions: Vec::new(),
            cli_versions_loading: false,
            cli_updating_id: None,
            ext_history_fts_mode: false,
            ext_history_fts_hits: Vec::new(),
            ext_history_fts_stats: tylos_agent::SessionSearchStats::default(),
            ext_history_fts_indexing: false,
            git_graph_open: false,
            git_graph_commits: Vec::new(),
            git_conflicts: Vec::new(),
            git_in_progress_op: None,
            git_error_banner: None,
            git_error_details_open: false,
            pr_checks_report: None,
            pr_checks_loading: false,
            git_issues_expanded: false,
            csv_table_tabs: HashSet::new(),
            csv_page_by_tab: HashMap::new(),
            coding_pet_tick: 0,
            active_feature_tip_index: 0,
            pipelines_snapshot: None,
            pipelines_loading: false,
            pipelines_stages_loading: false,
            pipelines_error: None,
            pipelines_selected_id: None,
            pipelines_selected_job_id: None,
            pipelines_job_log: None,
            pipelines_job_log_loading: false,
            pipelines_branch_only: false,
            pipelines_log_errors_only: false,
            pipeline_token_panel_open: false,
            pipeline_token_insecure_http: false,
            pipeline_token_input,
            pipelines_last_notified: None,
        };

        let weak_self = cx.entity().downgrade();
        let w_open_wt = weak_self.clone();
        let w_switch = weak_self.clone();
        let w_notice = weak_self.clone();
        let w_badge = weak_self.clone();
        let w_open_acc = weak_self.clone();
        let w_sw_acc = weak_self.clone();
        let w_ref_q = weak_self.clone();
        let w_sel_model = weak_self.clone();
        let w_def_prof = weak_self.clone();
        let w_open_file = weak_self.clone();
        let w_open_sc = weak_self.clone();
        let w_open_ext_hist = weak_self.clone();
        let w_open_jobs = weak_self.clone();
        let w_open_file_at = weak_self.clone();
        let w_insert_code = weak_self.clone();
        let w_run_snip = weak_self.clone();
        let w_revert_file = weak_self.clone();
        let w_resolve_ctx = weak_self;
        view.agent_hub.update(cx, |hub, hub_cx| {
            hub.set_host_callbacks(
                Rc::new(move |wt_path, window, cx| {
                    let weak = w_open_wt.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.open_worktree_in_editor(wt_path, window, cx);
                        });
                    });
                }),
                Rc::new(move |window, cx| {
                    let weak = w_switch.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.toggle_agent_hub_mode(window, cx);
                        });
                    });
                }),
                Rc::new(move |msg, is_err, cx| {
                    let weak = w_notice.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.set_notice(msg, is_err, cx);
                        });
                    });
                }),
                Rc::new(move |attn, running, cx| {
                    let weak = w_badge.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |v, cx| {
                            if v.agent_attention_count != attn || v.agent_running_count != running {
                                v.agent_attention_count = attn;
                                v.agent_running_count = running;
                                cx.notify();
                            }
                        });
                    });
                }),
            );
            hub.set_account_callbacks(
                Rc::new(move |provider, window, cx| {
                    let weak = w_open_acc.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.open_agent_accounts_modal(provider, window, cx);
                        });
                    });
                }),
                Rc::new(move |provider, acc_id, cx| {
                    let weak = w_sw_acc.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.switch_agent_account(provider, acc_id, cx);
                        });
                    });
                }),
                Rc::new(move |cx| {
                    let weak = w_ref_q.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.refresh_agent_quotas_if_stale(Duration::from_secs(45), cx);
                        });
                    });
                }),
            );
            hub.set_on_select_model(Rc::new(move |profile_id, model_id, cx| {
                let weak = w_sel_model.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |v, cx| {
                        v.settings
                            .set_selected_model_for_profile(&profile_id, model_id);
                        v.sync_shared_settings();
                        let settings_clone = v.settings.clone();
                        v.tokio_rt.spawn_blocking(move || {
                            let _ = save_settings(&settings_clone);
                        });
                        cx.notify();
                    });
                });
            }));
            hub.set_on_default_profile_changed(Rc::new(move |profile_id, cx| {
                let weak = w_def_prof.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |v, cx| {
                        if v.settings.default_agent_profile != profile_id {
                            v.settings.default_agent_profile = profile_id;
                            v.sync_shared_settings();
                            let settings_clone = v.settings.clone();
                            v.tokio_rt.spawn_blocking(move || {
                                let _ = save_settings(&settings_clone);
                            });
                            cx.notify();
                        }
                    });
                });
            }));
            hub.set_editor_bridge_callbacks(
                Rc::new(move |path, window, cx| {
                    let weak = w_open_file.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.exit_agent_hub_to_ide();
                            v.open_file_in_tab(path, None, window, cx);
                        });
                    });
                }),
                Rc::new(move |window, cx| {
                    let weak = w_open_sc.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.exit_agent_hub_to_ide();
                            v.active_panel = SidebarPanel::SourceControl;
                            v.sidebar_visible = true;
                            v.refresh_all_repos(window, cx);
                            cx.notify();
                        });
                    });
                }),
            );
            hub.set_on_open_external_history(Rc::new(move |window, cx| {
                let weak = w_open_ext_hist.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |v, cx| {
                        v.open_external_history_modal(window, cx);
                    });
                });
            }));
            hub.set_on_open_jobs(Rc::new(move |window, cx| {
                let weak = w_open_jobs.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |v, cx| {
                        v.exit_agent_hub_to_ide();
                        v.open_bottom_tab(BottomTab::Jobs, window, cx);
                    });
                });
            }));
            hub.set_rich_chat_callbacks(
                Rc::new(move |path, line_opt, window, cx| {
                    let weak = w_open_file_at.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.exit_agent_hub_to_ide();
                            v.open_file_in_tab_at(path, line_opt.map(|l| (l, 1)), window, cx);
                        });
                    });
                }),
                Rc::new(move |code, window, cx| {
                    let weak = w_insert_code.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.insert_code_into_active_editor(&code, window, cx);
                        });
                    });
                }),
                Rc::new(move |cmd, window, cx| {
                    let weak = w_run_snip.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.run_snippet_in_terminal(&cmd, window, cx);
                        });
                    });
                }),
                Rc::new(move |abs_path, window, cx| {
                    let weak = w_revert_file.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |v, cx| {
                            v.revert_agent_changed_file(abs_path, window, cx);
                        });
                    });
                }),
            );
            hub.set_context_resolver(
                Rc::new(move |token, cx| {
                    w_resolve_ctx
                        .read_with(cx, |view, _| view.resolve_chat_virtual_context(token))
                        .ok()
                        .flatten()
                }),
                hub_cx,
            );
        });

        // Subscribe to AgentJobRegistry updates so the Status Bar pill and Jobs bottom tab
        // repaint live whenever ACP or Native AI starts/streams/exits a command or dev server.
        let mut jobs_rx = tylos_terminal::AgentJobRegistry::global().subscribe_changes();
        cx.spawn_in(window, async move |this, cx| {
            use futures_util::StreamExt as _;
            while jobs_rx.next().await.is_some() {
                while jobs_rx.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        view.start_lsp_background_loops(diag_rx, window, cx);
        view.refresh_tasks_and_extensions(cx);
        view.refresh_agent_quotas(cx);
        view.refresh_resource_snapshot(true, cx);
        view.apply_active_theme_and_notify(window, cx);

        // Lightweight periodic loop for live listening dev ports, disk warning, and optional Coding Pet animation.
        cx.spawn(async move |this, cx| {
            let mut tick_count: u64 = 0;
            loop {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                tick_count = tick_count.wrapping_add(1);
                let ok = this.update(cx, |v, cx| {
                    if v.settings.coding_pet_enabled
                        && (v.agent_running_count > 0 || v.agent_attention_count > 0)
                    {
                        v.coding_pet_tick = v.coding_pet_tick.wrapping_add(1);
                        cx.notify();
                    }
                    if tick_count % 5 == 0 {
                        v.refresh_resource_snapshot(true, cx);
                    }
                    if tick_count % 4 == 0 {
                        let has_active_pipe = v
                            .pipelines_snapshot
                            .as_ref()
                            .and_then(|s| s.primary_pipeline())
                            .is_some_and(|p| p.status.is_active());
                        if has_active_pipe || v.overlay == OverlayMode::GitPipelines {
                            v.refresh_active_repo_pipelines(true, cx);
                        }
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Handle Explorer / CLI launch targets cleanly:
        // - Folder or workspace manifest (`.code-workspace` / `.sublime-project` / `.tylos-workspace`): open workspace
        // - Regular source/text file: open its parent folder as workspace AND open that exact file in an active tab
        let mut launch_open_file: Option<PathBuf> = None;
        let explicit_target = initial_workspace.map(|raw| {
            let p = tylos_workspace::sanitize_explorer_launch_path(raw);
            if p.is_file() && !tylos_workspace::is_workspace_manifest_file(&p) {
                launch_open_file = Some(p.clone());
                p.parent().map(PathBuf::from).unwrap_or(p)
            } else {
                p
            }
        });

        let same_as_last_ws = match (&explicit_target, &session.last_workspace) {
            (None, _) => true,
            (Some(a), Some(b)) => {
                tylos_workspace::dunce_canonicalize(a) == tylos_workspace::dunce_canonicalize(b)
            }
            (Some(_), None) => false,
        };

        let target_ws = explicit_target
            .or_else(|| session.last_workspace.clone().filter(|p| p.exists()));
        if let Some(ws_path) = target_ws {
            view.open_workspace_path(ws_path, window, cx);
        }

        // Restore previously open files only when reopening the same workspace (never bleed unrelated tabs
        // when the user right-clicks a new folder/file with "Open with Tylos").
        if same_as_last_ws {
            let restore_files = session.open_files.clone();
            let restore_active = session.active_file.clone();
            for fpath in restore_files {
                if fpath.is_file() {
                    view.open_file_in_tab(fpath, None, window, cx);
                }
            }
            if let Some(act_path) = restore_active
                && let Some(ix) = view.tabs.iter().position(|t| t.path() == Some(&act_path))
            {
                view.active_tab = Some(ix);
            }
        }

        if let Some(file_to_open) = launch_open_file
            && file_to_open.is_file()
        {
            view.open_file_in_tab(file_to_open, None, window, cx);
        }

        view
    }

    /// Invoked when the user clicks the OS window close button.
    pub fn handle_window_close_request(&mut self, cx: &mut Context<Self>) -> bool {
        if self.allow_window_close {
            self.cleanup_on_exit(cx);
            return true;
        }
        if self.tabs.iter().any(|t| t.is_dirty()) {
            self.pending_confirm = Some(PendingConfirm::CloseAppWithDirtyTabs);
            cx.notify();
            return false;
        }
        self.persist_open_tabs_session();
        self.cleanup_on_exit(cx);
        true
    }

    pub fn cleanup_on_exit(&self, cx: &App) {
        tylos_workspace::set_keep_awake(false);
        self.sidecar.stop();
        tylos_terminal::AgentJobRegistry::global().kill_all_running();
        self.agent_hub.read(cx).shutdown_all_background();
        let mgr = Arc::clone(&self.lsp_manager);
        self.tokio_rt.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_millis(800), mgr.shutdown_all()).await;
        });
    }

    pub fn dismiss_toast(&mut self, toast_id: u64, cx: &mut Context<Self>) {
        self.toasts.retain(|t| t.id != toast_id);
        if self.toasts.is_empty() && self.notice_seq == toast_id {
            self.status_notice = None;
        }
        cx.notify();
    }

    pub fn set_notice(&mut self, msg: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.notice_seq = self.notice_seq.wrapping_add(1);
        let seq = self.notice_seq;
        let text = msg.into();
        let single_line = text
            .replace('\r', " ")
            .replace('\n', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        self.status_notice = Some((single_line, is_error));

        let kind = if is_error {
            crate::primitives::ToastKind::Error
        } else {
            crate::primitives::ToastKind::Success
        };
        // Avoid duplicate consecutive identical toasts; keep at most 4 stacked toasts.
        self.toasts.retain(|t| t.message != text);
        self.toasts.push(crate::primitives::ToastItem {
            id: seq,
            message: text,
            kind,
        });
        if self.toasts.len() > 4 {
            let drain = self.toasts.len() - 4;
            self.toasts.drain(0..drain);
        }
        cx.notify();

        let ttl = if is_error {
            Duration::from_secs(8)
        } else {
            Duration::from_secs(4)
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ttl).await;
            let _ = this.update(cx, |view, cx| {
                view.toasts.retain(|t| t.id != seq);
                if view.notice_seq == seq {
                    view.status_notice = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn persist_open_tabs_session(&mut self) {
        self.session.open_files = self
            .tabs
            .iter()
            .filter_map(|t| t.path().cloned())
            .collect();
        self.session.active_file = self
            .active_tab
            .and_then(|ix| self.tabs.get(ix))
            .and_then(|t| t.path().cloned());
        let _ = save_session(&self.session);
    }

    pub(crate) fn focused_tab_index(&self) -> Option<usize> {
        match self.active_pane {
            EditorPane::Secondary => self.split_tab.or(self.active_tab),
            EditorPane::Primary => self.active_tab,
        }
    }

    pub(crate) fn focused_editor_context(
        &self,
    ) -> Option<(Option<PathBuf>, &'static str, Entity<EditorState>)> {
        let ix = self.focused_tab_index()?;
        match self.tabs.get(ix)? {
            OpenTab::Editor {
                path,
                language,
                state,
                ..
            } => Some((path.clone(), *language, state.clone())),
            _ => None,
        }
    }

    // =========================================================================
    // Workspace & Explorer
    // =========================================================================

    pub fn pick_and_open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            match rx.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(folder) = paths.into_iter().next() {
                        let _ = this.update_in(cx, |view, window, cx| {
                            view.open_workspace_path(folder, window, cx);
                        });
                    }
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.set_notice(format!("Open folder failed: {err}"), true, cx);
                    });
                }
                Ok(Ok(None)) | Err(_) => {}
            }
        })
        .detach();
    }

    pub fn pick_and_open_workspace_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open Workspace".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            match rx.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(file) = paths.into_iter().next() {
                        let _ = this.update_in(cx, |view, window, cx| {
                            view.open_workspace_path(file, window, cx);
                        });
                    }
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.set_notice(format!("Open workspace failed: {err}"), true, cx);
                    });
                }
                Ok(Ok(None)) | Err(_) => {}
            }
        })
        .detach();
    }

    pub fn open_workspace_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workspace_path_inner(path, true, window, cx);
    }

    fn open_workspace_path_inner(
        &mut self,
        path: PathBuf,
        register_project: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match WorkspaceManifest::load(&path) {
            Ok(manifest) => {
                let prev_roots: Vec<PathBuf> = self
                    .workspace
                    .as_ref()
                    .map(|w| w.roots.iter().map(|r| r.path.clone()).collect())
                    .unwrap_or_default();
                let next_roots: Vec<PathBuf> =
                    manifest.roots.iter().map(|r| r.path.clone()).collect();
                if !prev_roots.is_empty() && prev_roots != next_roots {
                    self.close_all_clean_tabs(cx);
                    self.diagnostics_by_file.clear();
                    if let Ok(mut cache) = self.diagnostics_cache.write() {
                        cache.clear();
                    }
                    self.active_lsp_servers.clear();
                    self.search_results.clear();
                    self.references_results.clear();
                    let mgr = Arc::clone(&self.lsp_manager);
                    self.tokio_rt.spawn(async move {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(800),
                            mgr.shutdown_all(),
                        )
                        .await;
                    });
                }

                self.dir_cache.clear();
                self.expanded_dirs.clear();
                for root in &manifest.roots {
                    if manifest.roots.len() <= 3 {
                        self.expanded_dirs.insert(root.path.clone());
                    }
                }
                self.repo_roots = discover_repos(&manifest.roots);
                self.workspace = Some(manifest.clone());
                if register_project {
                    self.session.record_workspace(manifest.source_path.clone());
                    let _ = save_session(&self.session);
                }

                self.start_workspace_watcher(window, cx);
                self.refresh_tasks_and_extensions(cx);
                self.apply_active_theme_and_notify(window, cx);
                self.reindex_workspace_files(cx);
                self.refresh_all_repos(window, cx);

                let active_roots: Vec<PathBuf> =
                    manifest.roots.iter().map(|r| r.path.clone()).collect();
                let sync_roots = active_roots.clone();
                self.agent_hub.update(cx, |hub, cx| {
                    hub.set_active_editor_roots(active_roots);
                    if register_project && let Some(primary_root) = manifest.roots.first() {
                        let ws_file = if manifest.source_path.is_file() {
                            Some(manifest.source_path.clone())
                        } else {
                            None
                        };
                        hub.sync_workspace_root(
                            primary_root.path.clone(),
                            Some(manifest.name.clone()),
                            ws_file,
                            sync_roots,
                            window,
                            cx,
                        );
                    }
                });

                self.set_notice(
                    format!(
                        "Loaded '{}' ({} root(s), {} git repo(s))",
                        manifest.name,
                        manifest.roots.len(),
                        self.repo_roots.len()
                    ),
                    false,
                    cx,
                );
            }
            Err(err) => {
                self.set_notice(format!("Failed to open workspace: {err}"), true, cx);
            }
        }
    }

    pub fn toggle_dir_expanded(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.expanded_dirs.remove(&dir) {
            self.expanded_dirs.insert(dir);
        }
        cx.notify();
    }

    pub fn toggle_show_ignored(&mut self, cx: &mut Context<Self>) {
        self.settings.show_ignored_files = !self.settings.show_ignored_files;
        let _ = save_settings(&self.settings);
        self.dir_cache.clear();
        self.reindex_workspace_files(cx);
        cx.notify();
    }

    pub fn reindex_workspace_files(&mut self, cx: &mut Context<Self>) {
        let Some(ws) = self.workspace.clone() else {
            self.indexed_files.clear();
            return;
        };
        let show_ignored = self.settings.show_ignored_files;
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { index_workspace_files(&ws.roots, show_ignored, 25_000) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.indexed_files = files.clone();
                view.agent_hub.update(cx, |hub, cx| {
                    hub.sync_indexed_files(files, cx);
                    if let Some(root) = view
                        .workspace
                        .as_ref()
                        .and_then(|w| w.roots.first())
                        .map(|r| r.path.clone())
                    {
                        hub.sync_discovered_skills(&root, cx);
                    }
                });
                cx.notify();
            });
        })
        .detach();
    }

    // =========================================================================
    // Editor, Split Panes & Diff Tabs
    // =========================================================================

    fn build_show_document_handler(&self, cx: &Context<Self>) -> ShowDocumentHandler {
        let app_view = cx.entity().downgrade();
        Rc::new(move |params, window, cx| {
            let Some(path) = uri_to_path(&params.uri) else {
                return false;
            };
            let line_col = params
                .selection
                .map(|r| (r.start.line as usize + 1, r.start.character as usize + 1));
            let weak = app_view.clone();
            window.defer(cx, move |window, cx| {
                let _ = weak.update(cx, |view, cx| {
                    view.open_file_in_tab_at(path, line_col, window, cx);
                });
            });
            true
        })
    }

    pub fn new_untitled_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let soft_wrap = self.settings.soft_wrap;
        let tab_sz = TabSize {
            tab_size: self.settings.tab_size.max(1),
            hard_tabs: self.settings.hard_tabs,
        };
        let line_markers = Arc::new(RwLock::new(EditorLineMarkers::default()));
        let provider = Rc::new(TylosLineDecorationProvider {
            markers: Arc::clone(&line_markers),
        });

        let mut gutter_coll = None;
        let mut ruler_coll = None;
        let mut line_coll = None;

        let ed_state = cx.new(|cx| {
            let mut st = EditorState::new(window, cx)
                .language("text")
                .soft_wrap(soft_wrap)
                .tab_size(tab_sz)
                .indent_guides(true)
                .folding(true)
                .searchable(true)
                .replaceable(true);
            gutter_coll = Some(st.create_gutter_decorations_collection(Vec::new(), cx));
            ruler_coll = Some(st.create_overview_ruler_decorations_collection(Vec::new(), cx));
            line_coll = Some(st.create_line_decorations_collection(provider, cx));
            st
        });

        let sub = cx.subscribe_in(&ed_state, window, move |this, _, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev
                && let Some(tab) = this.tabs.iter_mut().find(|t| t.id() == id)
                && let OpenTab::Editor { is_dirty, .. } = tab
            {
                *is_dirty = true;
                cx.notify();
            }
        });

        ed_state.update(cx, |st, cx| {
            st.focus(window, cx);
        });

        self.tabs.push(OpenTab::Editor {
            id,
            path: None,
            title: format!("untitled-{id}"),
            language: "text",
            line_ending: tylos_editor::LineEnding::Lf,
            state: ed_state,
            is_dirty: false,
            disk_mtime: None,
            externally_modified: false,
            git_gutter: gutter_coll.unwrap(),
            diag_ruler: ruler_coll.unwrap(),
            line_decorations: line_coll.unwrap(),
            line_markers,
            lsp_change_seq: 0,
            _sub: sub,
        });
        let new_ix = self.tabs.len() - 1;
        self.assign_tab_to_focused_pane(new_ix);
        cx.notify();
    }

    pub fn open_file_in_tab(
        &mut self,
        path: PathBuf,
        go_to_line: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file_in_tab_at(path, go_to_line.map(|l| (l, 1)), window, cx);
    }

    pub fn open_file_in_tab_at(
        &mut self,
        path: PathBuf,
        go_to: Option<(usize, usize)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing_ix) = self.tabs.iter().position(|t| t.path() == Some(&path)) {
            self.assign_tab_to_focused_pane(existing_ix);
            if let Some((line, col)) = go_to
                && let OpenTab::Editor { state, .. } = &self.tabs[existing_ix]
            {
                let target_line = line.saturating_sub(1) as u32;
                let target_col = col.saturating_sub(1) as u32;
                state.update(cx, |ed, cx| {
                    ed.set_cursor_position(
                        gpui_kit::component::input::Position::new(target_line, target_col),
                        window,
                        cx,
                    );
                    ed.focus(window, cx);
                });
            }
            self.persist_open_tabs_session();
            self.refresh_current_line_blame(window, cx);
            cx.notify();
            return;
        }

        // Open raster images natively in the built-in Image Viewer tab instead of failing UTF-8 load.
        let ext_lower = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            ext_lower.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
        ) {
            let id = self.next_tab_id;
            self.next_tab_id += 1;
            let title = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("image")
                .to_string();
            let dimensions = image::image_dimensions(&path).ok();
            let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            self.tabs.push(OpenTab::Image {
                id,
                path,
                title,
                dimensions,
                size_bytes,
            });
            let new_ix = self.tabs.len() - 1;
            self.assign_tab_to_focused_pane(new_ix);
            self.persist_open_tabs_session();
            cx.notify();
            return;
        }

        let loaded = match load_text_file(&path) {
            Ok(file) => file,
            Err(err) => {
                self.set_notice(format!("Cannot open file: {err}"), true, cx);
                return;
            }
        };

        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let title = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let lang = loaded.language;
        let soft_wrap = self.settings.soft_wrap;
        let tab_sz = TabSize {
            tab_size: self.settings.tab_size.max(1),
            hard_tabs: self.settings.hard_tabs,
        };
        let content = loaded.content.clone();
        let disk_mtime = file_mtime(&path);

        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let ws_root = resolve_workspace_root_for_file(&path, &roots);

        let line_markers = Arc::new(RwLock::new(EditorLineMarkers {
            breakpoints: self
                .breakpoints
                .get(&path)
                .map(|v| v.iter().copied().collect())
                .unwrap_or_default(),
            active_debug_line: self
                .active_debug_location
                .as_ref()
                .filter(|(dp, _)| dp == &path)
                .map(|(_, l)| *l),
        }));
        let line_provider = Rc::new(TylosLineDecorationProvider {
            markers: Arc::clone(&line_markers),
        });

        let show_doc = self.build_show_document_handler(cx);
        let weak_fix = cx.entity().downgrade();
        let on_ai_quick_fix: crate::lsp_bridge::AiQuickFixCallback =
            Rc::new(move |diag_path, range, msg, window, cx| {
                let line_1 = range.start.line as usize + 1;
                let weak = weak_fix.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |view, cx| {
                        view.fix_diagnostic_with_ai(diag_path, line_1, msg, window, cx);
                    });
                });
            });
        let lsp_ctx = LspDocumentContext {
            file_path: path.clone(),
            workspace_root: ws_root,
            language: lang,
            lsp_manager: Arc::clone(&self.lsp_manager),
            tokio_rt: Arc::clone(&self.tokio_rt),
            diagnostics_cache: Arc::clone(&self.diagnostics_cache),
            shared_settings: Arc::clone(&self.shared_settings),
            on_ai_quick_fix: Some(on_ai_quick_fix),
        };
        let existing_diags = self
            .diagnostics_by_file
            .get(&path)
            .cloned()
            .unwrap_or_default();

        let mut gutter_coll = None;
        let mut ruler_coll = None;
        let mut line_coll = None;

        let ed_state = cx.new(|cx| {
            let mut st = EditorState::new(window, cx)
                .language(lang)
                .soft_wrap(soft_wrap)
                .tab_size(tab_sz)
                .indent_guides(true)
                .folding(true)
                .searchable(true)
                .replaceable(true);
            st.set_value(content, window, cx);
            if self.settings.lsp_enabled && lang != "text" {
                attach_lsp_providers(&mut st, lsp_ctx, show_doc);
            }
            if !existing_diags.is_empty() {
                apply_diagnostics_to_editor(&mut st, &existing_diags);
            }
            let ruler_items = build_diag_overview_decorations(st.text(), &existing_diags);
            gutter_coll = Some(st.create_gutter_decorations_collection(Vec::new(), cx));
            ruler_coll = Some(st.create_overview_ruler_decorations_collection(ruler_items, cx));
            line_coll = Some(st.create_line_decorations_collection(line_provider, cx));
            if let Some((line, col)) = go_to {
                let target_line = line.saturating_sub(1) as u32;
                let target_col = col.saturating_sub(1) as u32;
                st.set_cursor_position(
                    gpui_kit::component::input::Position::new(target_line, target_col),
                    window,
                    cx,
                );
            }
            st
        });

        let sub = cx.subscribe_in(&ed_state, window, move |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::Change = ev {
                if let Some(tab) = this.tabs.iter_mut().find(|t| t.id() == id)
                    && let OpenTab::Editor { is_dirty, .. } = tab
                {
                    *is_dirty = true;
                }
                this.schedule_lsp_did_change(id, window, cx);
                if this.settings.auto_save {
                    this.schedule_debounced_auto_save(id, window, cx);
                }
                cx.notify();
            }
        });

        ed_state.update(cx, |st, cx| {
            st.focus(window, cx);
        });

        self.tabs.push(OpenTab::Editor {
            id,
            path: Some(path.clone()),
            title,
            language: lang,
            line_ending: loaded.line_ending,
            state: ed_state,
            is_dirty: false,
            disk_mtime,
            externally_modified: false,
            git_gutter: gutter_coll.unwrap(),
            diag_ruler: ruler_coll.unwrap(),
            line_decorations: line_coll.unwrap(),
            line_markers,
            lsp_change_seq: 0,
            _sub: sub,
        });
        let new_ix = self.tabs.len() - 1;
        self.assign_tab_to_focused_pane(new_ix);
        self.persist_open_tabs_session();
        self.notify_lsp_did_open(&path, lang, loaded.content, window, cx);
        self.refresh_editor_git_gutter(new_ix, window, cx);
        self.refresh_current_line_blame(window, cx);
        cx.notify();
    }

    fn assign_tab_to_focused_pane(&mut self, ix: usize) {
        if self.active_pane == EditorPane::Secondary && self.split_tab.is_some() {
            self.split_tab = Some(ix);
        } else {
            self.active_tab = Some(ix);
        }
    }

    pub fn save_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.focused_tab_index() {
            self.save_tab_at(ix, window, cx);
        }
    }

    pub fn save_tab_by_id(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t.id() == id) {
            self.save_tab_at(ix, window, cx);
        }
    }

    pub fn save_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(tab) = self.tabs.get(ix) else {
            return false;
        };
        let OpenTab::Editor { id, path, .. } = tab else {
            return false;
        };
        let tab_id = *id;

        if path.is_none() {
            self.save_tab_as(ix, window, cx);
            return false;
        }

        if self.settings.format_on_save && Some(ix) == self.focused_tab_index() {
            self.format_and_save_tab_by_id(tab_id, window, cx);
            return true;
        }

        self.write_tab_to_disk_at(ix, window, cx)
    }

    pub(crate) fn write_tab_to_disk_by_id(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(ix) = self.tabs.iter().position(|t| t.id() == tab_id) {
            self.write_tab_to_disk_at(ix, window, cx)
        } else {
            false
        }
    }

    pub(crate) fn write_tab_to_disk_at(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.tabs.get(ix) else {
            return false;
        };
        let OpenTab::Editor {
            path,
            line_ending,
            state,
            ..
        } = tab
        else {
            return false;
        };

        let Some(target_path) = path.clone() else {
            self.save_tab_as(ix, window, cx);
            return false;
        };
        let eol = *line_ending;
        let state_ent = state.clone();

        let content = state_ent.read(cx).value().to_string();
        match save_text_file(&target_path, &content, eol) {
            Ok(()) => {
                let lang = detect_language(&target_path);
                let new_mtime = file_mtime(&target_path);
                if let Some(OpenTab::Editor {
                    is_dirty,
                    disk_mtime,
                    externally_modified,
                    ..
                }) = self.tabs.get_mut(ix)
                {
                    *is_dirty = false;
                    *disk_mtime = new_mtime;
                    *externally_modified = false;
                }
                let file_name = target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string();
                self.set_notice(format!("Saved {file_name}"), false, cx);

                // Notify LSP did_save & refresh Git gutter
                let roots = self
                    .workspace
                    .as_ref()
                    .map(|w| w.roots.clone())
                    .unwrap_or_default();
                let ws_root = resolve_workspace_root_for_file(&target_path, &roots);
                let mgr = Arc::clone(&self.lsp_manager);
                let p_lsp = target_path.clone();
                self.tokio_rt.spawn(async move {
                    if let Some(client) = mgr.existing_client(&ws_root, lang).await {
                        let _ = client.did_save(&p_lsp, &content);
                    }
                });
                self.refresh_editor_git_gutter(ix, window, cx);
                true
            }
            Err(err) => {
                self.set_notice(format!("Save failed: {err}"), true, cx);
                false
            }
        }
    }

    fn default_dialog_dir(&self, tab_path: Option<&Path>) -> PathBuf {
        let roots: Vec<PathBuf> = self
            .workspace
            .as_ref()
            .map(|w| w.roots.iter().map(|r| r.path.clone()).collect())
            .unwrap_or_default();
        let fallback = std::env::current_dir().unwrap_or_default();
        resolve_save_dialog_dir(tab_path, &roots, fallback)
    }

    pub fn save_tab_as(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(tab_id) = self.tabs.get(ix).map(|t| t.id()) {
            self.save_tab_as_by_id(tab_id, false, window, cx);
        }
        false
    }

    pub fn save_tab_as_by_id(
        &mut self,
        tab_id: u64,
        close_after_save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Editor { path, title, .. }) = self.tabs.iter().find(|t| t.id() == tab_id)
        else {
            return;
        };
        let initial_dir = self.default_dialog_dir(path.as_deref());
        let suggested_name = path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or(title.as_str())
            .to_string();

        let rx = cx.prompt_for_new_path(&initial_dir, Some(&suggested_name));
        cx.spawn_in(window, async move |this, cx| {
            match rx.await {
                Ok(Ok(Some(picked))) => {
                    let _ = this.update_in(cx, |view, window, cx| {
                        let Some(cur_ix) = view.tabs.iter().position(|t| t.id() == tab_id) else {
                            return;
                        };
                        let (content, line_ending, cursor_pos) = {
                            let Some(OpenTab::Editor {
                                line_ending, state, ..
                            }) = view.tabs.get(cur_ix)
                            else {
                                return;
                            };
                            let ed = state.read(cx);
                            (ed.value().to_string(), *line_ending, ed.cursor_position())
                        };
                        match save_text_file(&picked, &content, line_ending) {
                            Ok(()) => {
                                view.force_close_tab(cur_ix, cx);
                                if !close_after_save {
                                    if let Some(dup_ix) = view
                                        .tabs
                                        .iter()
                                        .position(|t| t.path() == Some(&picked))
                                    {
                                        view.force_close_tab(dup_ix, cx);
                                    }
                                    view.open_file_in_tab_at(
                                        picked.clone(),
                                        Some((
                                            cursor_pos.line as usize + 1,
                                            cursor_pos.character as usize + 1,
                                        )),
                                        window,
                                        cx,
                                    );
                                }
                                view.reindex_workspace_files(cx);
                                view.set_notice(
                                    format!("Saved as {}", picked.display()),
                                    false,
                                    cx,
                                );
                            }
                            Err(err) => {
                                view.set_notice(format!("Save As failed: {err}"), true, cx);
                            }
                        }
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.set_notice(format!("Save As failed: {err}"), true, cx);
                    });
                }
                Ok(Ok(None)) | Err(_) => {}
            }
        })
        .detach();
    }

    pub fn save_all_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut dirty_with_path: Vec<u64> = Vec::new();
        let mut dirty_untitled: Vec<u64> = Vec::new();
        for tab in &self.tabs {
            if tab.is_dirty() {
                if tab.path().is_some() {
                    dirty_with_path.push(tab.id());
                } else {
                    dirty_untitled.push(tab.id());
                }
            }
        }
        let mut saved = 0usize;
        for id in dirty_with_path {
            if let Some(ix) = self.tabs.iter().position(|t| t.id() == id)
                && self.save_tab_at(ix, window, cx)
            {
                saved += 1;
            }
        }
        if saved > 0 {
            self.set_notice(format!("Saved {saved} file(s)."), false, cx);
        }
        if let Some(&first_untitled) = dirty_untitled.first() {
            self.save_tab_as_by_id(first_untitled, false, window, cx);
        }
    }

    pub fn request_close_tab(&mut self, index: usize, pane: EditorPane, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.is_dirty() {
            self.pending_confirm = Some(PendingConfirm::CloseDirtyTab {
                tab_index: index,
                pane,
            });
            cx.notify();
            return;
        }
        self.force_close_tab(index, cx);
    }

    pub fn force_close_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if let OpenTab::Editor {
            path: Some(p),
            language,
            ..
        } = &self.tabs[index]
        {
            self.closed_tabs_history.retain(|old| old != p);
            self.closed_tabs_history.push(p.clone());
            if self.closed_tabs_history.len() > 25 {
                self.closed_tabs_history.remove(0);
            }
            let roots = self
                .workspace
                .as_ref()
                .map(|w| w.roots.clone())
                .unwrap_or_default();
            let ws_root = resolve_workspace_root_for_file(p, &roots);
            let mgr = Arc::clone(&self.lsp_manager);
            let p_owned = p.clone();
            let lang = *language;
            self.tokio_rt.spawn(async move {
                if let Some(client) = mgr.existing_client(&ws_root, lang).await {
                    let _ = client.did_close(&p_owned);
                }
            });
        }

        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active_tab = None;
            self.split_tab = None;
            self.active_pane = EditorPane::Primary;
        } else {
            if let Some(active) = self.active_tab {
                if active >= self.tabs.len() {
                    self.active_tab = Some(self.tabs.len() - 1);
                } else if active > index {
                    self.active_tab = Some(active - 1);
                }
            }
            if let Some(split) = self.split_tab {
                if split == index {
                    self.split_tab = None;
                    self.active_pane = EditorPane::Primary;
                } else if split >= self.tabs.len() {
                    self.split_tab = Some(self.tabs.len() - 1);
                } else if split > index {
                    self.split_tab = Some(split - 1);
                }
            }
        }
        self.persist_open_tabs_session();
        cx.notify();
    }

    pub fn close_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.request_close_tab(index, EditorPane::Primary, cx);
    }

    pub fn open_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open File".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            match rx.await {
                Ok(Ok(Some(paths))) => {
                    let _ = this.update_in(cx, |view, window, cx| {
                        for file in paths {
                            view.open_file_in_tab(file, None, window, cx);
                        }
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.set_notice(format!("Open file failed: {err}"), true, cx);
                    });
                }
                Ok(Ok(None)) | Err(_) => {}
            }
        })
        .detach();
    }

    pub fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(path) = self.closed_tabs_history.pop() {
            if path.is_file() {
                self.open_file_in_tab(path, None, window, cx);
                return;
            }
        }
        self.set_notice("No recently closed files to reopen.", false, cx);
    }

    pub fn close_other_tabs(&mut self, keep_index: usize, cx: &mut Context<Self>) {
        let Some(keep_id) = self.tabs.get(keep_index).map(|t| t.id()) else {
            return;
        };
        let mut ix = 0;
        let mut skipped_dirty = 0usize;
        while ix < self.tabs.len() {
            if self.tabs[ix].id() == keep_id {
                ix += 1;
            } else if self.tabs[ix].is_dirty() {
                skipped_dirty += 1;
                ix += 1;
            } else {
                self.force_close_tab(ix, cx);
            }
        }
        if skipped_dirty > 0 {
            self.set_notice(
                format!("Kept {skipped_dirty} unsaved tab(s); close them individually."),
                false,
                cx,
            );
        }
        cx.notify();
    }

    pub fn close_tabs_to_right(&mut self, from_index: usize, cx: &mut Context<Self>) {
        let mut ix = from_index.saturating_add(1);
        let mut skipped_dirty = 0usize;
        while ix < self.tabs.len() {
            if self.tabs[ix].is_dirty() {
                skipped_dirty += 1;
                ix += 1;
            } else {
                self.force_close_tab(ix, cx);
            }
        }
        if skipped_dirty > 0 {
            self.set_notice(
                format!("Kept {skipped_dirty} unsaved tab(s) to the right."),
                false,
                cx,
            );
        }
        cx.notify();
    }

    /// Handles OS file/folder drops (`ExternalPaths`) into the Tylos window.
    pub fn handle_external_file_drop(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let ai_visible = self.dual_mode.agent_hub_active || self.dual_mode.ai_drawer_visible;
        let mut opened_files = 0usize;
        let mut attached_imgs = 0usize;

        for p in paths {
            if p.is_dir() {
                self.open_workspace_path(p.clone(), window, cx);
                return;
            }
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_image = matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
            );
            if is_image && ai_visible {
                let label = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("image")
                    .to_string();
                let mime = match ext.as_str() {
                    "jpg" | "jpeg" => "image/jpeg",
                    "gif" => "image/gif",
                    "webp" => "image/webp",
                    "bmp" => "image/bmp",
                    _ => "image/png",
                };
                let p_clone = p.clone();
                self.agent_hub.update(cx, |hub, cx| {
                    hub.chat_view.update(cx, |chat, cx| {
                        chat.attached_images.push(tylos_workspace::PersistedAttachment {
                            path: p_clone,
                            mime_type: mime.to_string(),
                            label,
                        });
                        cx.notify();
                    });
                });
                attached_imgs += 1;
            } else {
                self.open_file_in_tab(p.clone(), None, window, cx);
                opened_files += 1;
            }
        }
        if attached_imgs > 0 {
            self.set_notice(
                format!("Attached {attached_imgs} image(s) to Agent Chat."),
                false,
                cx,
            );
        } else if opened_files > 0 {
            self.set_notice(format!("Opened {opened_files} dropped file(s)."), false, cx);
        }
    }

    pub fn close_all_clean_tabs(&mut self, cx: &mut Context<Self>) {
        let first_dirty_title = self
            .tabs
            .iter()
            .find(|t| t.is_dirty())
            .map(|t| t.title().to_string());
        let mut ix = 0;
        while ix < self.tabs.len() {
            if !self.tabs[ix].is_dirty() {
                self.force_close_tab(ix, cx);
            } else {
                ix += 1;
            }
        }
        if let Some(title) = first_dirty_title {
            self.set_notice(
                format!(
                    "Kept unsaved tab(s); close '{title}' individually to save/discard.",
                ),
                false,
                cx,
            );
        }
        cx.notify();
    }

    pub fn switch_tab_relative(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.is_empty() {
            return;
        }
        let len = self.tabs.len() as isize;
        let cur = self.focused_tab_index().unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(len) as usize;
        self.assign_tab_to_focused_pane(next);
        self.persist_open_tabs_session();
        self.refresh_current_line_blame(window, cx);
        if let Some(OpenTab::Editor { state, .. }) = self.tabs.get(next) {
            state.update(cx, |ed, cx| ed.focus(window, cx));
        }
        cx.notify();
    }

    pub fn set_ui_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        let clamped = (scale * 20.0).round() / 20.0;
        let next = clamped.clamp(
            tylos_workspace::MIN_UI_SCALE,
            tylos_workspace::MAX_UI_SCALE,
        );
        if (next - self.settings.ui_scale).abs() > 0.001 {
            self.settings.ui_scale = next;
            let _ = save_settings(&self.settings);
            self.sync_shared_settings();
            apply_typography(&self.settings, cx);
            self.set_notice(format!("UI Scale: {:.0}%", next * 100.0), false, cx);
        } else {
            apply_typography(&self.settings, cx);
        }
        cx.notify();
    }

    pub fn adjust_ui_scale(&mut self, delta: Option<f32>, cx: &mut Context<Self>) {
        let next = match delta {
            Some(d) => self.settings.clamped_ui_scale() + d,
            None => tylos_workspace::DEFAULT_UI_SCALE,
        };
        self.set_ui_scale(next, cx);
    }

    pub fn adjust_editor_zoom(&mut self, delta: Option<f32>, cx: &mut Context<Self>) {
        let next = match delta {
            Some(d) => (self.settings.font_size + d).clamp(11.0, 26.0),
            None => 15.0,
        };
        if (next - self.settings.font_size).abs() > f32::EPSILON {
            self.settings.font_size = next;
            let _ = save_settings(&self.settings);
            self.sync_shared_settings();
            apply_typography(&self.settings, cx);
            self.set_notice(format!("Editor font size: {next:.0} px"), false, cx);
        }
        cx.notify();
    }

    pub fn toggle_bottom_tab_panel(
        &mut self,
        tab: BottomTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal_visible && self.bottom_tab == tab {
            self.terminal_visible = false;
            self.root_focus.focus(window, cx);
            cx.notify();
        } else {
            self.open_bottom_tab(tab, window, cx);
        }
    }

    pub fn toggle_split_editor(&mut self, cx: &mut Context<Self>) {
        if self.split_tab.is_some() {
            self.split_tab = None;
            self.active_pane = EditorPane::Primary;
        } else if let Some(act) = self.active_tab {
            let other = (0..self.tabs.len()).find(|&ix| ix != act).unwrap_or(act);
            self.split_tab = Some(other);
            self.active_pane = EditorPane::Secondary;
        }
        cx.notify();
    }

    pub fn toggle_soft_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.soft_wrap = !self.settings.soft_wrap;
        let wrap = self.settings.soft_wrap;
        let _ = save_settings(&self.settings);
        for tab in &self.tabs {
            if let OpenTab::Editor { state, .. } = tab {
                state.update(cx, |ed, cx| ed.set_soft_wrap(wrap, window, cx));
            }
        }
        cx.notify();
    }

    pub fn open_goto_line_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focused_editor_context().is_none() {
            return;
        }
        self.overlay = OverlayMode::GoToLine;
        self.goto_line_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub fn submit_goto_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.goto_line_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        let (line_num, col_num) = match raw.split_once(':') {
            Some((l, c)) => (
                l.trim().parse::<usize>().unwrap_or(1),
                c.trim().parse::<usize>().unwrap_or(1),
            ),
            None => (raw.parse::<usize>().unwrap_or(1), 1usize),
        };
        self.overlay = OverlayMode::None;
        if let Some((_, _, state)) = self.focused_editor_context() {
            let target_line = line_num.saturating_sub(1) as u32;
            let target_col = col_num.saturating_sub(1) as u32;
            state.update(cx, |ed, cx| {
                ed.set_cursor_position(
                    gpui_kit::component::input::Position::new(target_line, target_col),
                    window,
                    cx,
                );
                ed.focus(window, cx);
            });
            self.refresh_current_line_blame(window, cx);
        }
        cx.notify();
    }

    // =========================================================================
    // Project Search & Replace
    // =========================================================================

    fn current_search_options(&self, cx: &App, max_results: usize) -> SearchOptions {
        SearchOptions {
            query: self.search_input.read(cx).value().to_string(),
            case_sensitive: self.search_case_sensitive,
            use_regex: self.search_use_regex,
            whole_word: self.search_whole_word,
            include_glob: self.search_include_input.read(cx).value().to_string(),
            exclude_glob: self.search_exclude_input.read(cx).value().to_string(),
            show_ignored: self.settings.show_ignored_files,
            max_results,
        }
    }

    pub fn run_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opts = self.current_search_options(cx, 500);
        if opts.query.trim().is_empty() {
            self.search_results.clear();
            cx.notify();
            return;
        }
        let Some(ws) = self.workspace.clone() else {
            self.set_notice("Open a workspace before searching.", true, cx);
            return;
        };

        self.search_running = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { search_workspace(&ws.roots, &opts) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.search_running = false;
                match res {
                    Ok(hits) => view.search_results = hits,
                    Err(err) => view.set_notice(format!("Search error: {err}"), true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn run_project_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opts = self.current_search_options(cx, 5000);
        let replacement = self.replace_input.read(cx).value().to_string();
        let Some(ws) = self.workspace.clone() else {
            return;
        };

        // Update dirty open editor tabs in-memory so unsaved edits are never silently skipped or clobbered.
        let mut dirty_paths: HashSet<PathBuf> = HashSet::new();
        let mut dirty_files_modified = 0usize;
        let mut dirty_replacements = 0usize;
        for tab in &mut self.tabs {
            if let OpenTab::Editor {
                path: Some(p),
                state,
                is_dirty: true,
                ..
            } = tab
            {
                dirty_paths.insert(p.clone());
                let cur_text = state.read(cx).value().to_string();
                if let Ok((updated, cnt)) =
                    tylos_search::replace_in_text(&cur_text, &opts, &replacement)
                    && cnt > 0
                {
                    state.update(cx, |ed, cx| {
                        let len = ed.text().len();
                        ed.set_selected_range(0..len, cx);
                        ed.replace(&updated, window, cx);
                    });
                    dirty_files_modified += 1;
                    dirty_replacements += cnt;
                }
            }
        }

        self.search_running = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    tylos_search::replace_in_workspace_excluding(
                        &ws.roots,
                        &opts,
                        &replacement,
                        &dirty_paths,
                    )
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.search_running = false;
                match res {
                    Ok(summary) => {
                        for ix in 0..view.tabs.len() {
                            if matches!(
                                view.tabs[ix],
                                OpenTab::Editor {
                                    path: Some(_),
                                    is_dirty: false,
                                    ..
                                }
                            ) {
                                view.reload_tab_from_disk(ix, window, cx);
                            }
                        }
                        let total_rep = summary.replacements + dirty_replacements;
                        let total_files = summary.files_modified + dirty_files_modified;
                        view.set_notice(
                            format!(
                                "Replaced {total_rep} occurrence(s) in {total_files} file(s)."
                            ),
                            false,
                            cx,
                        );
                        view.run_project_search(window, cx);
                    }
                    Err(err) => view.set_notice(format!("Replace failed: {err}"), true, cx),
                }
            });
        })
        .detach();
    }

    pub fn replace_in_search_file(
        &mut self,
        file_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opts = self.current_search_options(cx, 5000);
        if opts.query.trim().is_empty() {
            return;
        }
        let replacement = self.replace_input.read(cx).value().to_string();

        // If the file is open and dirty in an editor tab, replace directly in-memory.
        if let Some(ix) = self.tabs.iter().position(|t| t.path() == Some(&file_path))
            && let OpenTab::Editor {
                state,
                is_dirty: true,
                ..
            } = &self.tabs[ix]
        {
            let cur_text = state.read(cx).value().to_string();
            match tylos_search::replace_in_text(&cur_text, &opts, &replacement) {
                Ok((updated, cnt)) if cnt > 0 => {
                    state.update(cx, |ed, cx| {
                        let len = ed.text().len();
                        ed.set_selected_range(0..len, cx);
                        ed.replace(&updated, window, cx);
                    });
                    self.set_notice(
                        format!("Replaced {cnt} occurrence(s) in open unsaved tab."),
                        false,
                        cx,
                    );
                    self.run_project_search(window, cx);
                }
                Ok(_) => self.set_notice("No matches found in file.", false, cx),
                Err(err) => self.set_notice(format!("Replace failed: {err}"), true, cx),
            }
            return;
        }

        match tylos_search::replace_in_single_file(&file_path, &opts, &replacement) {
            Ok(cnt) if cnt > 0 => {
                if let Some(ix) = self.tabs.iter().position(|t| t.path() == Some(&file_path)) {
                    self.reload_tab_from_disk(ix, window, cx);
                }
                self.set_notice(
                    format!(
                        "Replaced {cnt} occurrence(s) in {}.",
                        self.compute_relative_path(&file_path)
                    ),
                    false,
                    cx,
                );
                self.run_project_search(window, cx);
            }
            Ok(_) => self.set_notice("No matches replaced in file.", false, cx),
            Err(err) => self.set_notice(format!("Replace failed: {err}"), true, cx),
        }
    }

    pub fn replace_single_search_match(
        &mut self,
        file_path: PathBuf,
        line_number: usize,
        column: usize,
        match_len: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opts = self.current_search_options(cx, 5000);
        if opts.query.trim().is_empty() {
            return;
        }
        let replacement = self.replace_input.read(cx).value().to_string();

        // If the file is open and dirty in an editor tab, do column-targeted replace in-memory.
        if let Some(ix) = self.tabs.iter().position(|t| t.path() == Some(&file_path))
            && let OpenTab::Editor {
                state,
                is_dirty: true,
                ..
            } = &self.tabs[ix]
        {
            let cur_text = state.read(cx).value().to_string();
            let mut lines: Vec<String> = cur_text.split_inclusive('\n').map(String::from).collect();
            if line_number > 0 && line_number <= lines.len() {
                let target_line = &lines[line_number - 1];
                let col_byte = target_line
                    .char_indices()
                    .nth(column.saturating_sub(1))
                    .map(|(b, _)| b);
                if let Some(start_b) = col_byte {
                    let end_b = (start_b + match_len).min(target_line.len());
                    if target_line.is_char_boundary(end_b) && end_b > start_b {
                        let mut replaced_line = String::with_capacity(target_line.len() + replacement.len());
                        replaced_line.push_str(&target_line[..start_b]);
                        replaced_line.push_str(&replacement);
                        replaced_line.push_str(&target_line[end_b..]);
                        lines[line_number - 1] = replaced_line;
                        let updated = lines.concat();
                        state.update(cx, |ed, cx| {
                            let len = ed.text().len();
                            ed.set_selected_range(0..len, cx);
                            ed.replace(&updated, window, cx);
                        });
                        self.set_notice("Replaced match in open tab.", false, cx);
                        self.run_project_search(window, cx);
                        return;
                    }
                }
            }
            self.set_notice("Match no longer present at that line.", false, cx);
            return;
        }

        match tylos_search::replace_single_match_in_file(
            &file_path,
            line_number,
            column,
            match_len,
            &replacement,
        ) {
            Ok(true) => {
                if let Some(ix) = self.tabs.iter().position(|t| t.path() == Some(&file_path)) {
                    self.reload_tab_from_disk(ix, window, cx);
                }
                self.set_notice("Replaced match.", false, cx);
                self.run_project_search(window, cx);
            }
            Ok(false) => self.set_notice("Match no longer present at that location.", false, cx),
            Err(err) => self.set_notice(format!("Replace failed: {err}"), true, cx),
        }
    }

    // =========================================================================
    // Async Multi-Repo Git & Diff Viewer
    // =========================================================================

    pub fn refresh_all_repos(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_all_repos_internal(false, window, cx);
    }

    pub fn refresh_all_repos_silent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_all_repos_internal(true, window, cx);
    }

    fn refresh_all_repos_internal(
        &mut self,
        silent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws) = self.workspace.clone() else {
            self.repos.clear();
            self.repo_roots.clear();
            return;
        };
        if self.git_refreshing_bg {
            return;
        }

        let initial_roots = discover_repos(&ws.roots);
        self.repo_roots = initial_roots;
        self.git_refreshing_bg = true;
        if !silent {
            self.git_busy = true;
            cx.notify();
        }

        cx.spawn_in(window, async move |this, cx| {
            let (roots, states) = cx
                .background_executor()
                .spawn(async move {
                    let roots = discover_repos(&ws.roots);
                    let states = inspect_repos_parallel(&roots);
                    (roots, states)
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                let prev_root = view
                    .repos
                    .get(view.selected_repo)
                    .map(|r| r.summary.root.clone());
                view.repo_roots = roots;
                view.repos = states;
                view.git_refreshing_bg = false;
                view.git_busy = false;
                view.last_git_refresh_finished = Some(std::time::Instant::now());

                if let Some(prev) = prev_root
                    && let Some(pos) = view.repos.iter().position(|r| r.summary.root == prev)
                {
                    view.selected_repo = pos;
                } else if let Some(first_dirty) = view
                    .repos
                    .iter()
                    .position(|r| !r.staged.is_empty() || !r.unstaged.is_empty())
                {
                    view.selected_repo = first_dirty;
                } else {
                    view.selected_repo = 0;
                }
                view.refresh_all_editor_gutters(window, cx);
                view.refresh_active_repo_conflicts_and_graph(cx);
                if view.pipelines_snapshot.is_none() && !view.repos.is_empty() {
                    view.refresh_active_repo_pipelines(true, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_diff_tab(
        &mut self,
        repo_root: PathBuf,
        rel_path: String,
        staged: bool,
        untracked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rr_bg = repo_root.clone();
        let rp_bg = rel_path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let conflict_text = if !staged {
                        Self::file_has_conflict_markers(&rr_bg, &rp_bg)
                    } else {
                        None
                    };
                    let diff = get_file_diff(&rr_bg, &rp_bg, staged, untracked)?;
                    Ok::<_, anyhow::Error>((diff, conflict_text))
                })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok((diff, conflict_text)) => {
                    let (files, is_conflict) = if let Some(ref text) = conflict_text
                        && let Ok(conflict_file) = DiffFile::parse_conflicts(rel_path.clone(), text)
                    {
                        (vec![conflict_file], true)
                    } else if diff.raw_patch.trim().is_empty() {
                        (Vec::new(), false)
                    } else {
                        (DiffFile::parse(&diff.raw_patch).unwrap_or_default(), false)
                    };
                    let mode = view.diff_mode;
                    let title = format!(
                        "{} ({})",
                        Path::new(&rel_path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(&rel_path),
                        if is_conflict {
                            "Conflict"
                        } else if staged {
                            "Staged"
                        } else {
                            "Working"
                        }
                    );

                    if let Some(existing_ix) = view.tabs.iter().position(|t| match t {
                        OpenTab::Diff {
                            repo_root: rr,
                            rel_path: rp,
                            staged: st,
                            ..
                        } => rr == &repo_root && rp == &rel_path && *st == staged,
                        _ => false,
                    }) {
                        if let OpenTab::Diff {
                            diff_state,
                            hunks,
                            mode: m,
                            is_conflict: ic,
                            ..
                        } = &mut view.tabs[existing_ix]
                        {
                            *hunks = diff.hunks;
                            *m = mode;
                            *ic = is_conflict;
                            diff_state.update(cx, |ds, cx| {
                                ds.set_files(files, cx);
                                ds.set_mode(mode, cx);
                            });
                        }
                        view.active_tab = Some(existing_ix);
                        cx.notify();
                        return;
                    }

                    let id = view.next_tab_id;
                    view.next_tab_id += 1;
                    let diff_state = cx.new(|cx| {
                        let mut st = DiffState::new(files, cx);
                        st.set_mode(mode, cx);
                        st
                    });

                    view.tabs.push(OpenTab::Diff {
                        id,
                        repo_root,
                        rel_path,
                        staged,
                        is_conflict,
                        title,
                        diff_state,
                        mode,
                        hunks: diff.hunks,
                    });
                    view.active_tab = Some(view.tabs.len() - 1);
                    cx.notify();
                }
                Err(err) => {
                    view.set_notice(format!("Diff error: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    pub fn open_commit_diff_tab(
        &mut self,
        repo_root: PathBuf,
        commit: CommitEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing_ix) = self.tabs.iter().position(|t| match t {
            OpenTab::CommitDiff {
                repo_root: rr,
                commit: existing,
                ..
            } => rr == &repo_root && existing.short_id == commit.short_id,
            _ => false,
        }) {
            self.active_tab = Some(existing_ix);
            cx.notify();
            return;
        }

        let short_id = commit.short_id.clone();
        let repo_root_bg = repo_root.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { get_commit_diff(&repo_root_bg, &short_id) })
                .await;

            let _ = this.update(cx, |view, cx| match res {
                Ok(raw_patch) => {
                    if let Some(existing_ix) = view.tabs.iter().position(|t| match t {
                        OpenTab::CommitDiff {
                            repo_root: rr,
                            commit: existing,
                            ..
                        } => rr == &repo_root && existing.short_id == commit.short_id,
                        _ => false,
                    }) {
                        view.active_tab = Some(existing_ix);
                        cx.notify();
                        return;
                    }

                    let files = if raw_patch.trim().is_empty() {
                        Vec::new()
                    } else {
                        DiffFile::parse(&raw_patch).unwrap_or_default()
                    };
                    let mode = view.diff_mode;
                    let summary_preview: String = commit.summary.chars().take(24).collect();
                    let suffix = if commit.summary.chars().count() > 24 {
                        "…"
                    } else {
                        ""
                    };
                    let title = format!("{} · {}{}", commit.short_id, summary_preview, suffix);
                    let id = view.next_tab_id;
                    view.next_tab_id += 1;
                    let diff_state = cx.new(|cx| {
                        let mut st = DiffState::new(files, cx);
                        st.set_mode(mode, cx);
                        st
                    });

                    view.tabs.push(OpenTab::CommitDiff {
                        id,
                        repo_root,
                        commit,
                        title,
                        diff_state,
                        mode,
                    });
                    view.active_tab = Some(view.tabs.len() - 1);
                    cx.notify();
                }
                Err(err) => {
                    view.set_notice(format!("Commit diff failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    pub fn stage_or_unstage_file(
        &mut self,
        repo_root: PathBuf,
        rel_path: String,
        stage: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.git_busy = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    if stage {
                        stage_file(&repo_root, &rel_path)
                    } else {
                        unstage_file(&repo_root, &rel_path)
                    }
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                if let Err(err) = res {
                    view.set_notice(format!("Git error: {err}"), true, cx);
                } else {
                    view.refresh_all_repos(window, cx);
                }
            });
        })
        .detach();
    }

    pub fn stage_or_unstage_all(
        &mut self,
        repo_root: PathBuf,
        stage: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.git_busy = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    if stage {
                        stage_all(&repo_root)
                    } else {
                        unstage_all(&repo_root)
                    }
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                if let Err(err) = res {
                    view.set_notice(format!("Git error: {err}"), true, cx);
                } else {
                    view.refresh_all_repos(window, cx);
                }
            });
        })
        .detach();
    }

    pub fn discard_repo_file(
        &mut self,
        repo_root: PathBuf,
        rel_path: String,
        is_untracked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.git_busy = true;
        cx.notify();
        let rp = rel_path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { discard_file(&repo_root, &rp, is_untracked) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                if let Err(err) = res {
                    view.set_notice(format!("Discard failed: {err}"), true, cx);
                } else {
                    view.set_notice(format!("Discarded {rel_path}"), false, cx);
                    view.refresh_all_repos(window, cx);
                }
            });
        })
        .detach();
    }

    pub fn apply_diff_hunk_action(
        &mut self,
        tab_index: usize,
        hunk_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Diff {
            repo_root,
            rel_path,
            staged,
            hunks,
            ..
        }) = self.tabs.get(tab_index)
        else {
            return;
        };
        let Some(hunk) = hunks.get(hunk_index) else {
            return;
        };
        let repo_root = repo_root.clone();
        let rel_path = rel_path.clone();
        let staged = *staged;
        let patch = hunk.apply_patch.clone();

        cx.spawn_in(window, async move |this, cx| {
            let rr = repo_root.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    if staged {
                        unstage_hunk(&rr, &patch)
                    } else {
                        stage_hunk(&rr, &patch)
                    }
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| match res {
                Ok(()) => {
                    view.set_notice(
                        if staged {
                            format!("Unstaged hunk #{}", hunk_index + 1)
                        } else {
                            format!("Staged hunk #{}", hunk_index + 1)
                        },
                        false,
                        cx,
                    );
                    view.open_diff_tab(repo_root, rel_path, staged, false, window, cx);
                    view.refresh_all_repos(window, cx);
                }
                Err(err) => {
                    view.set_notice(format!("Hunk apply failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    /// Reverts a single unstaged working-tree hunk on disk (`git apply -R`) and reloads open tabs.
    pub fn revert_diff_hunk_action(
        &mut self,
        tab_index: usize,
        hunk_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Diff {
            repo_root,
            rel_path,
            staged,
            hunks,
            ..
        }) = self.tabs.get(tab_index)
        else {
            return;
        };
        if *staged {
            return;
        }
        let Some(hunk) = hunks.get(hunk_index) else {
            return;
        };
        let repo_root = repo_root.clone();
        let rel_path = rel_path.clone();
        let patch = hunk.apply_patch.clone();

        cx.spawn_in(window, async move |this, cx| {
            let rr = repo_root.clone();
            let res = cx
                .background_executor()
                .spawn(async move { revert_hunk(&rr, &patch) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| match res {
                Ok(()) => {
                    let abs = repo_root.join(&rel_path);
                    for i in 0..view.tabs.len() {
                        if let Some(OpenTab::Editor {
                            path: Some(p),
                            is_dirty,
                            ..
                        }) = view.tabs.get(i)
                            && !*is_dirty
                            && p == &abs
                        {
                            view.reload_tab_from_disk(i, window, cx);
                        }
                    }
                    view.set_notice(format!("Reverted hunk #{}", hunk_index + 1), false, cx);
                    view.open_diff_tab(repo_root, rel_path, false, false, window, cx);
                    view.refresh_all_repos(window, cx);
                }
                Err(err) => {
                    view.set_notice(format!("Revert hunk failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    /// Inserts a Markdown code block snippet into the active Editor tab at the current cursor/selection.
    pub fn insert_code_into_active_editor(
        &mut self,
        code: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if code.is_empty() {
            return;
        }
        self.exit_agent_hub_to_ide();
        let Some(active_ix) = self.focused_tab_index() else {
            cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            self.set_notice("No open editor — copied snippet to clipboard", false, cx);
            return;
        };
        let Some(OpenTab::Editor {
            id,
            state,
            is_dirty,
            ..
        }) = self.tabs.get_mut(active_ix)
        else {
            cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            self.set_notice("Active tab is not an editor — copied to clipboard", false, cx);
            return;
        };
        let tab_id = *id;
        state.update(cx, |ed, cx| {
            ed.replace(code, window, cx);
            ed.focus(window, cx);
        });
        *is_dirty = true;
        self.schedule_lsp_did_change(tab_id, window, cx);
        self.set_notice("Inserted code snippet into editor (Ctrl+Z to undo)", false, cx);
        cx.notify();
    }

    /// Runs a shell snippet from an Agent Chat code block as a live managed job and opens the Jobs tab.
    pub fn run_snippet_in_terminal(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return;
        }
        self.exit_agent_hub_to_ide();
        let cwd = self.preferred_terminal_cwd();
        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe".to_string(),
            vec!["/C".to_string(), trimmed.to_string()],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "sh".to_string(),
            vec!["-c".to_string(), trimmed.to_string()],
        );
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let log_path = std::env::temp_dir().join(format!(
            "tylos_snippet_job_{}_{ts}.log",
            std::process::id()
        ));
        match tylos_terminal::TerminalSession::spawn_command(tylos_terminal::TerminalSpawnOptions {
            session_id: None,
            log_path_override: Some(log_path.clone()),
            cwd: cwd.clone(),
            program,
            args,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: 32,
            cols: 120,
            prompt_patterns: Vec::new(),
        }) {
            Ok((session, _rx)) => {
                let job_id = tylos_terminal::AgentJobRegistry::global().register_job(
                    tylos_terminal::RegisterAgentJob {
                        job_id: None,
                        task_id: None,
                        command: trimmed.to_string(),
                        cwd,
                        source: "chat".to_string(),
                        is_background: true,
                        session,
                        log_path: Some(log_path),
                    },
                );
                self.selected_job_id = Some(job_id);
                self.open_bottom_tab(BottomTab::Jobs, window, cx);
                self.set_notice("Running snippet in Agent Jobs", false, cx);
            }
            Err(err) => {
                self.set_notice(format!("Failed to run snippet: {err}"), true, cx);
            }
        }
    }

    /// Resolves live IDE virtual `@context` mentions (`@problems`, `@git`, `@diff`, `@terminal`,
    /// `@folder[:path]`, `@symbol[:query]`) into compact structured context for Agent Chat.
    pub fn resolve_chat_virtual_context(&self, token: &str) -> Option<String> {
        let lower = token.to_ascii_lowercase();
        if lower == "problems" {
            let mut lines = Vec::new();
            for (path, diags) in &self.diagnostics_by_file {
                let rel = self.compute_relative_path(path);
                for d in diags {
                    let sev = match d.severity {
                        Some(lsp_types::DiagnosticSeverity::ERROR) => "ERROR",
                        Some(lsp_types::DiagnosticSeverity::WARNING) => "WARN",
                        _ => "INFO",
                    };
                    lines.push(format!(
                        "[{sev}] {}:{}:{} — {}",
                        rel,
                        d.range.start.line + 1,
                        d.range.start.character + 1,
                        d.message
                    ));
                    if lines.len() >= 60 {
                        break;
                    }
                }
                if lines.len() >= 60 {
                    break;
                }
            }
            return Some(if lines.is_empty() {
                "No workspace LSP errors or warnings currently reported.".to_string()
            } else {
                lines.join("\n")
            });
        }
        if lower == "git" || lower == "diff" {
            if self.repos.is_empty() {
                return Some("No Git repository detected in the active workspace.".to_string());
            }
            let mut out = String::new();
            for repo in self.repos.iter().take(4) {
                let name = repo
                    .summary
                    .root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("repo");
                out.push_str(&format!(
                    "Repo `{name}` on branch `{}` (staged: {}, unstaged: {}):\n",
                    repo.summary.branch,
                    repo.staged.len(),
                    repo.unstaged.len()
                ));
                for f in repo.staged.iter().take(20) {
                    out.push_str(&format!("  [staged {:?}] {}\n", f.status, f.path));
                }
                for f in repo.unstaged.iter().take(30) {
                    out.push_str(&format!("  [unstaged {:?}] {}\n", f.status, f.path));
                }
                if lower == "diff"
                    && let Ok(diff_txt) = tylos_git::collect_diff_for_ai(&repo.summary.root)
                    && !diff_txt.raw_diff.trim().is_empty()
                {
                    let clipped: String = diff_txt.raw_diff.chars().take(6000).collect();
                    out.push_str("\n```diff\n");
                    out.push_str(&clipped);
                    out.push_str("\n```\n");
                }
            }
            return Some(out);
        }
        if lower == "terminal" {
            if let Some((_, tab)) = self.active_terminal_session() {
                let snap = tab.session.snapshot();
                let sel = self
                    .term_selection
                    .map(|s| crate::terminal_panel::extract_selected_text(&snap, s))
                    .unwrap_or_default();
                let body = if !sel.trim().is_empty() {
                    sel
                } else {
                    tab.session.visible_plain_text()
                };
                if !body.trim().is_empty() {
                    let lines: Vec<&str> = body.lines().collect();
                    let start = lines.len().saturating_sub(60);
                    return Some(format!(
                        "Terminal `{}` (cwd: {}):\n```\n{}\n```",
                        tab.title,
                        tab.cwd.display(),
                        lines[start..].join("\n")
                    ));
                }
            }
            let reg = tylos_terminal::AgentJobRegistry::global();
            if let Some(first_job) = reg.list_jobs().into_iter().next()
                && let Ok(out) = reg.read_output(&first_job.job_id, 60)
                && !out.trim().is_empty()
            {
                return Some(format!(
                    "Recent Agent Job `{}` (`{}`):\n```\n{}\n```",
                    first_job.job_id, first_job.command, out
                ));
            }
            return Some("No active terminal or job output available.".to_string());
        }
        if lower.starts_with("url:") {
            let url = token[4..].trim().to_string();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Some(format!("Invalid @url mention '{url}' (must start with http:// or https://)."));
            }
            let fetched = self.tokio_rt.block_on(async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    tylos_ai::fetch_url_readable(&url),
                )
                .await
            });
            return Some(match fetched {
                Ok(Ok(body)) => body.chars().take(8000).collect(),
                Ok(Err(err)) => format!("Failed to fetch URL: {err}"),
                Err(_) => "Fetching URL timed out after 8 seconds.".to_string(),
            });
        }
        if lower == "folder" || lower.starts_with("folder:") {
            let prefix = token
                .split_once(':')
                .map(|(_, p)| p.replace('\\', "/"))
                .unwrap_or_default();
            let prefix_lower = prefix.to_ascii_lowercase();
            let matched: Vec<String> = self
                .indexed_files
                .iter()
                .filter(|f| {
                    prefix_lower.is_empty()
                        || f.display_path
                            .replace('\\', "/")
                            .to_ascii_lowercase()
                            .starts_with(&prefix_lower)
                })
                .take(80)
                .map(|f| format!("- {}", f.display_path))
                .collect();
            return Some(if matched.is_empty() {
                format!("No workspace files matched folder prefix '{prefix}'.")
            } else {
                format!(
                    "Workspace files{} ({} shown):\n{}",
                    if prefix.is_empty() {
                        String::new()
                    } else {
                        format!(" under `{prefix}`")
                    },
                    matched.len(),
                    matched.join("\n")
                )
            });
        }
        if lower == "symbol" || lower.starts_with("symbol:") {
            let query = token.split_once(':').map(|(_, q)| q).unwrap_or("");
            let syms = tylos_search::index_workspace_symbols(&self.indexed_files, 3000);
            let hits = tylos_search::fuzzy_filter_symbols(&syms, query, 30);
            return Some(if hits.is_empty() {
                format!("No workspace symbols matched '{query}'.")
            } else {
                hits.into_iter()
                    .map(|h| {
                        format!(
                            "- [{}] {} ({}:{})",
                            h.entry.kind.label(),
                            h.entry.name,
                            h.entry.display_path,
                            h.entry.line
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        None
    }

    /// Reverts a single file modified by an agent (`git checkout -- <file>` or removes untracked file).
    pub fn revert_agent_changed_file(
        &mut self,
        abs_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut target_repo: Option<(PathBuf, String, bool)> = None;
        for repo in &self.repos {
            if let Ok(rel) = abs_path.strip_prefix(&repo.summary.root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let is_untracked = repo
                    .unstaged
                    .iter()
                    .find(|f| f.path == rel_str)
                    .is_some_and(|f| matches!(f.status, tylos_git::FileStatus::Untracked));
                target_repo = Some((repo.summary.root.clone(), rel_str, is_untracked));
                break;
            }
        }
        // Fallback: search upwards for `.git` (handles isolated worktree paths outside `self.repos`).
        if target_repo.is_none() {
            let mut cur = abs_path.parent();
            while let Some(dir) = cur {
                if dir.join(".git").exists()
                    && let Ok(rel) = abs_path.strip_prefix(dir)
                {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    target_repo = Some((dir.to_path_buf(), rel_str, false));
                    break;
                }
                cur = dir.parent();
            }
        }
        let Some((repo_root, rel_str, is_untracked)) = target_repo else {
            self.set_notice("Cannot revert file: not inside a Git repository", true, cx);
            return;
        };
        let abs_clone = abs_path.clone();
        let rel_notice = rel_str.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    // Try tracked checkout first; if git says pathspec did not match, remove untracked.
                    match discard_file(&repo_root, &rel_str, is_untracked) {
                        Ok(()) => Ok(()),
                        Err(_) if !is_untracked => discard_file(&repo_root, &rel_str, true),
                        Err(e) => Err(e),
                    }
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| match res {
                Ok(()) => {
                    for i in 0..view.tabs.len() {
                        if let Some(OpenTab::Editor {
                            path: Some(p),
                            is_dirty,
                            ..
                        }) = view.tabs.get(i)
                            && !*is_dirty
                            && p == &abs_clone
                        {
                            view.reload_tab_from_disk(i, window, cx);
                        }
                    }
                    view.refresh_all_repos(window, cx);
                    view.agent_hub.update(cx, |hub, cx| {
                        hub.refresh_selected_task_diff(cx);
                    });
                    view.set_notice(format!("Reverted {rel_notice}"), false, cx);
                }
                Err(err) => {
                    view.set_notice(format!("Revert failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    pub fn toggle_diff_mode(&mut self, cx: &mut Context<Self>) {
        self.diff_mode = match self.diff_mode {
            DiffMode::Unified => DiffMode::Split,
            DiffMode::Split => DiffMode::Unified,
            _ => DiffMode::Unified,
        };
        let mode = self.diff_mode;
        for tab in &mut self.tabs {
            match tab {
                OpenTab::Diff {
                    diff_state,
                    mode: tab_mode,
                    ..
                }
                | OpenTab::CommitDiff {
                    diff_state,
                    mode: tab_mode,
                    ..
                } => {
                    *tab_mode = mode;
                    diff_state.update(cx, |ds, cx| ds.set_mode(mode, cx));
                }
                _ => {}
            }
        }
        cx.notify();
    }

    pub fn commit_selected_repo(
        &mut self,
        and_push: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repos.get(self.selected_repo).cloned() else {
            return;
        };
        let msg = self.commit_input.read(cx).value().to_string();
        if msg.trim().is_empty() {
            self.set_notice("Write or generate a commit message first.", true, cx);
            return;
        }
        let repo_root = repo.summary.root.clone();
        let branch_name = repo.summary.branch.clone();
        let had_staged = !repo.staged.is_empty();
        let amend = self.git_amend;

        self.git_busy = true;
        self.git_error_banner = None;
        self.git_error_details_open = false;
        cx.notify();

        let root_for_ui = repo_root.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    if !had_staged && !amend {
                        stage_all(&repo_root)?;
                    }
                    let sha = if amend {
                        commit_amend(&repo_root, &msg)?
                    } else {
                        git_commit(&repo_root, &msg)?
                    };
                    let push_err = if and_push {
                        match git_push(&repo_root) {
                            Ok(_) => None,
                            Err(err) => {
                                let friendly =
                                    classify_git_error("push", &branch_name, &err.to_string());
                                if friendly.kind == GitActionErrorKind::RemoteAhead {
                                    let _ = git_fetch(&repo_root);
                                }
                                Some(friendly)
                            }
                        }
                    } else {
                        None
                    };
                    Ok::<(String, Option<tylos_git::GitFriendlyError>), anyhow::Error>((
                        sha, push_err,
                    ))
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok((sha, None)) => {
                        view.git_amend = false;
                        view.commit_input
                            .update(cx, |ta, cx| ta.set_value("", window, cx));
                        view.set_notice(
                            if and_push {
                                format!("Committed & pushed ({sha})")
                            } else if amend {
                                format!("Amended commit ({sha})")
                            } else {
                                format!("Committed ({sha})")
                            },
                            false,
                            cx,
                        );
                        view.refresh_all_repos(window, cx);
                    }
                    Ok((sha, Some(push_friendly))) => {
                        view.git_amend = false;
                        view.commit_input
                            .update(cx, |ta, cx| ta.set_value("", window, cx));
                        let summary = format!("Committed ({sha}) — {}", push_friendly.title);
                        view.git_error_banner = Some((root_for_ui, push_friendly));
                        view.git_error_details_open = false;
                        view.set_notice(summary, true, cx);
                        view.refresh_all_repos(window, cx);
                    }
                    Err(err) => {
                        let friendly = classify_git_error("commit", "", &err.to_string());
                        let summary = format!("{}: {}", friendly.title, friendly.description);
                        view.git_error_banner = Some((root_for_ui, friendly));
                        view.git_error_details_open = false;
                        view.set_notice(summary, true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn sync_selected_repo(
        &mut self,
        action: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repos.get(self.selected_repo).cloned() else {
            return;
        };
        let root = repo.summary.root;
        let root_for_ui = root.clone();
        let branch = repo.summary.branch;
        self.git_busy = true;
        self.git_error_banner = None;
        self.git_error_details_open = false;
        cx.notify();

        let action_label = match action {
            "push" => "Push",
            "pull" => "Pull",
            "pull_rebase" => "Pull (Rebase)",
            "sync" | "sync_merge" => "Sync Changes",
            "publish" => "Publish Branch",
            "stash_pull" => "Stash, Pull & Restore",
            "stash_sync" => "Stash, Sync & Restore",
            _ => "Fetch",
        };

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let op_res = match action {
                        "push" => git_push(&root),
                        "pull" => git_pull(&root),
                        "pull_rebase" => git_pull_rebase(&root),
                        "sync" => git_sync_branch(&root, true),
                        "sync_merge" => git_sync_branch(&root, false),
                        "publish" => git_push_set_upstream(&root, &branch),
                        "stash_pull" => git_stash_pull_and_pop(&root, true, false),
                        "stash_sync" => git_stash_pull_and_pop(&root, true, true),
                        _ => git_fetch(&root),
                    };
                    match op_res {
                        Ok(out) => Ok(out),
                        Err(err) => {
                            let friendly = classify_git_error(action, &branch, &err.to_string());
                            if friendly.kind == GitActionErrorKind::RemoteAhead {
                                // Auto-fetch so Source Control immediately displays incoming `↓ N` count.
                                let _ = git_fetch(&root);
                            }
                            Err(friendly)
                        }
                    }
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok(_) => {
                        view.git_error_banner = None;
                        view.git_error_details_open = false;
                        view.set_notice(format!("{action_label} completed."), false, cx);
                        view.refresh_all_repos(window, cx);
                    }
                    Err(friendly) => {
                        let short_toast = match friendly.kind {
                            GitActionErrorKind::RemoteAhead => format!(
                                "{} — click 'Pull & Push' in Source Control.",
                                friendly.title
                            ),
                            GitActionErrorKind::NoUpstream => format!(
                                "{} — click 'Publish Branch' in Source Control.",
                                friendly.title
                            ),
                            _ => format!("{}: {}", friendly.title, friendly.description),
                        };
                        view.git_error_banner = Some((root_for_ui, friendly));
                        view.git_error_details_open = false;
                        view.set_notice(short_toast, true, cx);
                        // Always refresh so behind counts & merge conflicts appear immediately.
                        view.refresh_all_repos(window, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn checkout_repo_branch(
        &mut self,
        repo_root: PathBuf,
        branch: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.git_busy = true;
        self.git_error_banner = None;
        self.git_error_details_open = false;
        cx.notify();
        let b = branch.clone();
        let root_for_ui = repo_root.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { checkout_branch(&repo_root, &b) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok(()) => {
                        view.git_error_banner = None;
                        view.set_notice(format!("Switched to branch {branch}"), false, cx);
                        view.refresh_all_repos(window, cx);
                    }
                    Err(err) => {
                        let friendly = classify_git_error("checkout", &branch, &err.to_string());
                        let summary = format!("{}: {}", friendly.title, friendly.description);
                        view.git_error_banner = Some((root_for_ui, friendly));
                        view.git_error_details_open = false;
                        view.set_notice(summary, true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn create_new_branch_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.repos.get(self.selected_repo).cloned() else {
            return;
        };
        let branch_name = self.branch_input.read(cx).value().to_string();
        if branch_name.trim().is_empty() {
            return;
        }
        let root = repo.summary.root;
        let b = branch_name.clone();
        self.git_busy = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { create_branch(&root, &b) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok(()) => {
                        view.branch_input
                            .update(cx, |inp, cx| inp.set_value("", window, cx));
                        view.set_notice(format!("Created branch {branch_name}"), false, cx);
                        view.refresh_all_repos(window, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Branch create failed: {err}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    // =========================================================================
    // Local GPU/CPU AI Commit Generation
    // =========================================================================

    pub fn refresh_ai_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.settings.ollama_url.clone();
        let (tx, mut rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            let res = probe_ollama(&url).await;
            let _ = tx.unbounded_send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update(cx, |view, cx| {
                    match res {
                        Ok(models) => {
                            view.ollama_online = true;
                            view.ollama_models = models;
                        }
                        Err(_) => {
                            view.ollama_online = false;
                            view.ollama_models.clear();
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn select_ai_model(&mut self, model: String, cx: &mut Context<Self>) {
        self.settings.ai_model = model.clone();
        self.persist_settings_and_sync(cx);
        self.set_notice(format!("Commit model set to {model}"), false, cx);
    }

    pub fn persist_settings_and_sync(&mut self, cx: &mut Context<Self>) {
        let _ = save_settings(&self.settings);
        self.sync_shared_settings();
        let cloned = self.settings.clone();
        self.agent_hub.update(cx, |hub, cx| {
            hub.update_settings(cloned, cx);
        });
        cx.notify();
    }

    pub fn cycle_commit_style(&mut self, cx: &mut Context<Self>) {
        self.commit_style = self.commit_style.next();
        self.settings.commit_style = self.commit_style.into();
        let _ = save_settings(&self.settings);
        cx.notify();
    }

    pub fn toggle_commit_language(&mut self, cx: &mut Context<Self>) {
        self.commit_language = self.commit_language.toggle();
        self.settings.commit_language = self.commit_language.into();
        let _ = save_settings(&self.settings);
        cx.notify();
    }

    pub fn free_ai_vram_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidecar.stop();
        let url = self.settings.ollama_url.clone();
        let model = self.settings.ai_model.clone();
        let ollama_online = self.ollama_online;
        let (tx, mut rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            if ollama_online {
                let _ = unload_ollama_model(&url, &model).await;
            }
            let _ = tx.unbounded_send(());
        });
        cx.spawn_in(window, async move |this, cx| {
            let _ = rx.next().await;
            let _ = this.update(cx, |view, cx| {
                view.set_notice("Released AI VRAM / RAM.", false, cx);
            });
        })
        .detach();
    }

    pub fn generate_ai_commit_for_selected_repo(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ai_generating {
            return;
        }
        let Some(repo) = self.repos.get(self.selected_repo).cloned() else {
            self.set_notice("No active repository selected.", true, cx);
            return;
        };

        let diff_src = match collect_diff_for_ai(&repo.summary.root) {
            Ok(d) => d,
            Err(err) => {
                self.set_notice(format!("Cannot inspect diff: {err}"), true, cx);
                return;
            }
        };

        self.ai_generating = true;
        self.ai_status = "Preparing diff...".to_string();
        self.commit_input
            .update(cx, |ta, cx| ta.set_value("", window, cx));
        cx.notify();

        let req = AiCommitRequest {
            raw_diff: diff_src.raw_diff,
            untracked_files: diff_src.untracked_files,
            backend_mode: self.settings.backend_mode,
            ollama_url: self.settings.ollama_url.clone(),
            model: self.settings.ai_model.clone(),
            keep_alive_secs: self.settings.keep_alive_secs,
            style: self.commit_style,
            language: self.commit_language,
            hardware: self.hardware.clone(),
        };
        let sidecar = self.sidecar.clone();
        let (tx, mut rx) = mpsc::unbounded();

        self.tokio_rt.spawn(async move {
            let tx_ev = tx.clone();
            let res = generate_commit_streaming(req, &sidecar, move |ev| {
                let _ = tx_ev.unbounded_send(ev);
            })
            .await;
            if let Err(err) = res {
                let _ = tx.unbounded_send(AiStreamEvent::Error(err.to_string()));
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            let mut streamed = String::new();
            while let Some(ev) = rx.next().await {
                let terminal = matches!(ev, AiStreamEvent::Done(_) | AiStreamEvent::Error(_));
                let _ = this.update_in(cx, |view, window, cx| match ev {
                    AiStreamEvent::Status(s) => {
                        view.ai_status = s;
                        cx.notify();
                    }
                    AiStreamEvent::Token(tok) => {
                        streamed.push_str(&tok);
                        let snapshot = streamed.clone();
                        view.commit_input
                            .update(cx, |ta, cx| ta.set_value(snapshot, window, cx));
                    }
                    AiStreamEvent::Done(final_msg) => {
                        view.ai_generating = false;
                        view.ai_status = "Generated".to_string();
                        view.commit_input
                            .update(cx, |ta, cx| ta.set_value(final_msg, window, cx));
                        view.set_notice("Commit message ready.", false, cx);
                    }
                    AiStreamEvent::Error(err) => {
                        view.ai_generating = false;
                        view.ai_status = "Error".to_string();
                        view.set_notice(format!("Commit generation failed: {err}"), true, cx);
                    }
                });
                if terminal {
                    break;
                }
            }
        })
        .detach();
    }

    // =========================================================================
    // Overlays & Command Palette Execution
    // =========================================================================

    pub fn open_quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = OverlayMode::QuickOpen;
        self.overlay_selected_index = 0;
        self.quick_open_query.clear();
        self.quick_open_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = OverlayMode::CommandPalette;
        self.overlay_selected_index = 0;
        self.palette_query.clear();
        self.palette_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub fn execute_palette_command(
        &mut self,
        cmd_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd_id {
            "open_file" => self.open_file_dialog(window, cx),
            "open_folder" => self.pick_and_open_folder(window, cx),
            "open_workspace" => self.pick_and_open_workspace_file(window, cx),
            "new_file" => self.new_untitled_file(window, cx),
            "quick_open" => self.open_quick_open(window, cx),
            "save_file" => self.save_active_tab(window, cx),
            "save_as" => {
                if let Some(ix) = self.focused_tab_index() {
                    self.save_tab_as(ix, window, cx);
                }
            }
            "save_all" => self.save_all_tabs(window, cx),
            "close_tab" => {
                if let Some(ix) = self.focused_tab_index() {
                    let pane = self.active_pane;
                    self.request_close_tab(ix, pane, cx);
                }
            }
            "close_all_tabs" => self.close_all_clean_tabs(cx),
            "next_tab" => self.switch_tab_relative(1, window, cx),
            "prev_tab" => self.switch_tab_relative(-1, window, cx),
            "go_to_line" => self.open_goto_line_modal(window, cx),
            "split_editor" => self.toggle_split_editor(cx),
            "toggle_sidebar" => {
                self.sidebar_visible = !self.sidebar_visible;
                cx.notify();
            }
            "toggle_bottom_panel" => self.toggle_terminal(window, cx),
            "toggle_terminal" => self.toggle_bottom_tab_panel(BottomTab::Terminal, window, cx),
            "toggle_jobs" => self.toggle_bottom_tab_panel(BottomTab::Jobs, window, cx),
            "toggle_problems" => self.toggle_bottom_tab_panel(BottomTab::Problems, window, cx),
            "toggle_output" => self.toggle_bottom_tab_panel(BottomTab::Output, window, cx),
            "toggle_debug_console" => {
                self.toggle_bottom_tab_panel(BottomTab::DebugConsole, window, cx);
            }
            "zoom_in" => self.adjust_ui_scale(Some(0.10), cx),
            "zoom_out" => self.adjust_ui_scale(Some(-0.10), cx),
            "zoom_reset" => self.adjust_ui_scale(None, cx),
            "editor_font_in" => self.adjust_editor_zoom(Some(1.0), cx),
            "editor_font_out" => self.adjust_editor_zoom(Some(-1.0), cx),
            "editor_font_reset" => self.adjust_editor_zoom(None, cx),
            "toggle_comment" => self.editor_toggle_line_comment(window, cx),
            "delete_line" => self.editor_delete_line(window, cx),
            "duplicate_line_down" => self.editor_duplicate_line(true, window, cx),
            "move_line_up" => self.editor_move_line(true, window, cx),
            "move_line_down" => self.editor_move_line(false, window, cx),
            "select_line" => self.editor_select_line(cx),
            "add_next_occurrence" => self.editor_add_next_occurrence(cx),
            "select_all_occurrences" => self.editor_select_all_occurrences(cx),
            "new_terminal" => self.spawn_terminal_tab(None, window, cx),
            "new_terminal_in_folder" => {
                self.overlay_selected_index = 0;
                self.overlay = OverlayMode::TerminalFolderPicker;
                cx.notify();
            }
            "format_document" => self.format_active_document(window, cx),
            "rename_symbol" => self.open_rename_symbol_modal(window, cx),
            "find_references" => self.find_references_at_cursor(window, cx),
            "toggle_soft_wrap" => self.toggle_soft_wrap(window, cx),
            "toggle_ignored" => self.toggle_show_ignored(cx),
            "search_workspace" => {
                self.active_panel = SidebarPanel::Search;
                self.sidebar_visible = true;
                self.search_input.update(cx, |inp, cx| inp.focus(window, cx));
                cx.notify();
            }
            "refresh_git" => {
                self.active_panel = SidebarPanel::SourceControl;
                self.sidebar_visible = true;
                self.refresh_all_repos(window, cx);
            }
            "git_stage_all" => {
                if let Some(repo) = self.repos.get(self.selected_repo) {
                    self.stage_or_unstage_all(repo.summary.root.clone(), true, window, cx);
                }
            }
            "git_stash_push" => {
                if let Some(repo) = self.repos.get(self.selected_repo) {
                    self.stash_push_repo(repo.summary.root.clone(), window, cx);
                }
            }
            "git_blame_line" => self.refresh_current_line_blame(window, cx),
            "ai_generate_commit" => {
                self.active_panel = SidebarPanel::SourceControl;
                self.sidebar_visible = true;
                self.generate_ai_commit_for_selected_repo(window, cx);
            }
            "ai_free_vram" => self.free_ai_vram_now(window, cx),
            "toggle_agent_hub" => self.toggle_agent_hub_mode(window, cx),
            "toggle_ai_drawer" => self.toggle_ai_drawer_panel(window, cx),
            "inline_edit" => self.open_inline_edit(window, cx),
            "add_selection_to_chat" => self.send_selection_to_ai(None, false, window, cx),
            "open_agent_accounts" => self.open_agent_accounts_modal(None, window, cx),
            "open_external_history" => self.open_external_history_modal(window, cx),
            "open_jump_palette" => self.open_jump_palette(window, cx),
            "open_git_pipelines" => self.open_git_pipelines_modal(window, cx),
            "open_resource_manager" => self.open_resource_manager_modal(0, cx),
            "toggle_floating_dashboard" => self.toggle_floating_dashboard(cx),
            "toggle_keep_awake" => {
                self.settings.keep_awake_while_agents_run =
                    !self.settings.keep_awake_while_agents_run;
                if !self.settings.keep_awake_while_agents_run {
                    tylos_workspace::set_keep_awake(false);
                } else if self.agent_running_count > 0 {
                    tylos_workspace::set_keep_awake(true);
                }
                self.sync_shared_settings();
                let s = self.settings.clone();
                self.tokio_rt.spawn_blocking(move || {
                    let _ = save_settings(&s);
                });
                self.agent_hub
                    .update(cx, |hub, cx| hub.update_settings(self.settings.clone(), cx));
                self.set_notice(
                    if self.settings.keep_awake_while_agents_run {
                        "Keep Awake while agents run: ON"
                    } else {
                        "Keep Awake while agents run: OFF"
                    },
                    false,
                    cx,
                );
                cx.notify();
            }
            "toggle_coding_pet" => {
                self.settings.coding_pet_enabled = !self.settings.coding_pet_enabled;
                self.sync_shared_settings();
                let s = self.settings.clone();
                self.tokio_rt.spawn_blocking(move || {
                    let _ = save_settings(&s);
                });
                self.set_notice(
                    if self.settings.coding_pet_enabled {
                        "Status Bar Coding Pet enabled"
                    } else {
                        "Status Bar Coding Pet hidden"
                    },
                    false,
                    cx,
                );
                cx.notify();
            }
            "toggle_inline_completions" => {
                self.settings.inline_completion_enabled = !self.settings.inline_completion_enabled;
                let _ = save_settings(&self.settings);
                self.sync_shared_settings();
                self.set_notice(
                    if self.settings.inline_completion_enabled {
                        "Inline AI Ghost Completions enabled"
                    } else {
                        "Inline AI Ghost Completions disabled"
                    },
                    false,
                    cx,
                );
                cx.notify();
            }
            "go_to_symbol" => self.open_symbol_overlay(false, window, cx),
            "go_to_workspace_symbol" => self.open_symbol_overlay(true, window, cx),
            "toggle_diff_mode" => self.toggle_diff_mode(cx),
            "toggle_breakpoint" => self.toggle_breakpoint_at_cursor(window, cx),
            "debug_start" => self.debug_start_or_continue(window, cx),
            "debug_stop" => self.debug_stop(window, cx),
            "open_settings_file" => {
                let path = tylos_config_dir().join("settings.toml");
                if !path.exists() {
                    let _ = save_settings(&self.settings);
                }
                self.open_file_in_tab(path, None, window, cx);
            }
            "open_settings" => {
                self.open_settings_modal(window, cx);
            }
            _ => {}
        }
    }

    pub fn open_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = OverlayMode::Settings;
        self.refresh_ai_status(window, cx);
        cx.notify();
    }

    pub fn sync_shared_settings(&self) {
        if let Ok(mut g) = self.shared_settings.write() {
            *g = self.settings.clone();
        }
    }

    // =========================================================================
    // Rendering Helpers
    // =========================================================================

    fn activity_button(
        &self,
        id: &'static str,
        icon: LucideIcon,
        panel: SidebarPanel,
        tooltip: &'static str,
        badge_count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = self.sidebar_visible && self.active_panel == panel;
        let icon_color = if is_active {
            text_primary()
        } else {
            text_muted()
        };
        let badge_label = if badge_count > 99 {
            "99+".to_string()
        } else {
            badge_count.to_string()
        };

        div()
            .relative()
            .w_full()
            .h(rems(2.85))
            .flex()
            .items_center()
            .justify_center()
            .when(is_active, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(7.))
                        .bottom(px(7.))
                        .w(px(2.5))
                        .rounded_r(px(2.))
                        .bg(accent()),
                )
            })
            .child(
                div()
                    .rounded(px(7.))
                    .bg(if is_active { bg_elevated() } else { bg_rail() })
                    .child(
                        Button::new(id)
                            .ghost()
                            .tooltip(tooltip)
                            .icon(Icon::new(icon).size(icon_md()).text_color(icon_color))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.sidebar_visible && this.active_panel == panel {
                                    this.sidebar_visible = false;
                                } else {
                                    this.active_panel = panel;
                                    this.sidebar_visible = true;
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when(badge_count > 0, |el| {
                el.child(
                    div()
                        .absolute()
                        .right(px(3.))
                        .top(px(2.))
                        .min_w(px(16.))
                        .px_1()
                        .rounded(px(99.))
                        .bg(accent())
                        .text_center()
                        .text_size(text_badge())
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .text_color(bg_canvas())
                        .child(badge_label),
                )
            })
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ws_name = self.workspace.as_ref().map(|w| w.name.clone());
        let branch_name = self
            .repos
            .get(self.selected_repo)
            .map(|r| r.summary.branch.clone());
        let hub_active = self.dual_mode.agent_hub_active;
        let sidebar_on = !hub_active && self.sidebar_visible;
        let bottom_on = !hub_active && self.terminal_visible;
        let ai_on = !hub_active && self.dual_mode.ai_drawer_visible;

        TitleBar::new()
            .h(rems(2.5))
            .bg(bg_rail())
            .border_b_1()
            .border_color(border_subtle())
            .child(
                h_flex()
                    .w_full()
                    .h_full()
                    .items_center()
                    .justify_between()
                    .pr_2()
                    .gap_3()
                    // Left: Brand + Workspace + Git Branch
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                gpui_kit::img(tylos_logo_image())
                                    .w(rems(1.25))
                                    .h(rems(1.25))
                                    .rounded(px(4.)),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("Tylos"),
                            )
                            .when_some(ws_name, |el, name| {
                                el.child(
                                    div()
                                        .text_size(text_meta())
                                        .text_color(text_muted())
                                        .child("/"),
                                )
                                .child(
                                    div()
                                        .text_size(text_body())
                                        .text_color(text_secondary())
                                        .truncate()
                                        .max_w(rems(15.))
                                        .child(SharedString::from(name)),
                                )
                            })
                            .when_some(branch_name, |el, branch| {
                                el.child(
                                    h_flex()
                                        .id("titlebar-branch-pill")
                                        .occlude()
                                        .px_2()
                                        .py_1()
                                        .gap_1p5()
                                        .rounded(px(5.))
                                        .hover(|s| s.bg(bg_surface()))
                                        .items_center()
                                        .cursor_pointer()
                                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.exit_agent_hub_to_ide();
                                            this.active_panel = SidebarPanel::SourceControl;
                                            this.sidebar_visible = true;
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(LucideIcon::GitBranch)
                                                .size(icon_sm())
                                                .text_color(text_muted()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_secondary())
                                                .truncate()
                                                .max_w(rems(12.))
                                                .child(SharedString::from(branch)),
                                        ),
                                )
                            }),
                    )
                    // Center: Command Center Pill
                    .child(
                        h_flex()
                            .id("titlebar-cmd-center")
                            .occlude()
                            .w(rems(24.))
                            .max_w(rems(30.))
                            .h(rems(1.875))
                            .px_3()
                            .rounded(px(7.))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_subtle())
                            .hover(|s| s.border_color(border_strong()))
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_quick_open(window, cx);
                            }))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .min_w_0()
                                    .child(
                                        Icon::new(LucideIcon::Search)
                                            .size(icon_sm())
                                            .text_color(text_muted()),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_secondary())
                                            .truncate()
                                            .child("Search files or commands..."),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(text_badge())
                                    .text_color(text_muted())
                                    .flex_shrink_0()
                                    .child("Ctrl+P"),
                            ),
                    )
                    // Right: Layout Toggles (with Tooltips) + Segmented [ Editor | Agents ] Switch
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                h_flex()
                                    .occlude()
                                    .items_center()
                                    .gap_0p5()
                                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        Button::new("titlebar-toggle-sidebar")
                                            .small()
                                            .with_variant(if sidebar_on {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .tooltip("Toggle Primary Side Bar (Ctrl+B)")
                                            .icon(
                                                Icon::new(LucideIcon::PanelLeft)
                                                    .size(icon_md())
                                                    .text_color(if sidebar_on {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    }),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.dual_mode.agent_hub_active {
                                                    this.exit_agent_hub_to_ide();
                                                    this.sidebar_visible = true;
                                                } else {
                                                    this.sidebar_visible = !this.sidebar_visible;
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("titlebar-toggle-bottom")
                                            .small()
                                            .with_variant(if bottom_on {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .tooltip("Toggle Terminal & Bottom Panel (Ctrl+J)")
                                            .icon(
                                                Icon::new(LucideIcon::PanelBottom)
                                                    .size(icon_md())
                                                    .text_color(if bottom_on {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    }),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.dual_mode.agent_hub_active {
                                                    this.exit_agent_hub_to_ide();
                                                    this.open_bottom_tab(BottomTab::Terminal, window, cx);
                                                } else {
                                                    this.toggle_terminal(window, cx);
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("titlebar-toggle-ai")
                                            .small()
                                            .with_variant(if ai_on {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .tooltip("Toggle AI Chat Drawer (Ctrl+Shift+I)")
                                            .icon(
                                                Icon::new(LucideIcon::PanelRight)
                                                    .size(icon_md())
                                                    .text_color(if ai_on {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    }),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if this.dual_mode.agent_hub_active {
                                                    this.exit_agent_hub_to_ide();
                                                    this.dual_mode.ai_drawer_visible = true;
                                                    this.agent_hub.update(cx, |hub, cx| {
                                                        hub.focus_composer(window, cx);
                                                    });
                                                    cx.notify();
                                                } else {
                                                    this.toggle_ai_drawer_panel(window, cx);
                                                }
                                            })),
                                    ),
                            )
                            .child(div().w(px(1.)).h(rems(1.)).bg(border_subtle()))
                            // Clear Segmented [ Editor | Agents ] Switch
                            .child(
                                h_flex()
                                    .occlude()
                                    .p(px(2.))
                                    .gap_0p5()
                                    .rounded(px(7.))
                                    .bg(bg_canvas())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        Button::new("titlebar-mode-editor")
                                            .small()
                                            .with_variant(if !hub_active {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .tooltip("Code Editor Workspace (Ctrl+Shift+A)")
                                            .icon(
                                                Icon::new(LucideIcon::Code)
                                                    .size(icon_xs())
                                                    .text_color(if !hub_active {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    }),
                                            )
                                            .label("Editor")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.dual_mode.agent_hub_active {
                                                    this.exit_agent_hub_to_ide();
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("titlebar-mode-agents")
                                            .small()
                                            .with_variant(if hub_active {
                                                gpui_kit::component::button::ButtonVariant::Secondary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .tooltip("Agents Mission Control (Ctrl+Shift+A)")
                                            .icon(
                                                Icon::new(LucideIcon::Bot)
                                                    .size(icon_xs())
                                                    .text_color(if self.agent_attention_count > 0 {
                                                        warning()
                                                    } else if self.agent_running_count > 0 {
                                                        accent()
                                                    } else if hub_active {
                                                        text_primary()
                                                    } else {
                                                        text_muted()
                                                    }),
                                            )
                                            .label(if self.agent_attention_count > 0 {
                                                format!("Agents ({})", self.agent_attention_count)
                                            } else if self.agent_running_count > 0 {
                                                format!("Agents · {}", self.agent_running_count)
                                            } else {
                                                "Agents".to_string()
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if !this.dual_mode.agent_hub_active {
                                                    this.toggle_agent_hub_mode(window, cx);
                                                }
                                            })),
                                    ),
                            ),
                    ),
            )
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dirty_count = self.tabs.iter().filter(|t| t.is_dirty()).count();
        let is_split = self.split_tab.is_some();

        h_flex()
            .h(rems(2.5))
            .w_full()
            .bg(bg_rail())
            .border_b_1()
            .border_color(border_subtle())
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("editor-tabs-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_x_scrollbar()
                    .child(
                        h_flex()
                            .h_full()
                            .items_center()
                            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                                let is_primary_active = self.active_tab == Some(ix);
                                let is_split_active = self.split_tab == Some(ix);
                                let is_active = is_primary_active || is_split_active;
                                let title = tab.title().to_string();
                                let is_dirty = tab.is_dirty();
                                let is_diff = matches!(tab, OpenTab::Diff { .. });
                                let is_commit_diff = matches!(tab, OpenTab::CommitDiff { .. });

                                let (tab_icon, tab_icon_color) = if is_diff || is_commit_diff {
                                    (
                                        LucideIcon::FileDiff,
                                        if is_diff { warning() } else { accent() },
                                    )
                                } else {
                                    file_icon_and_color(&title)
                                };

                                h_flex()
                                    .id(("editor-tab", ix))
                                    .relative()
                                    .h_full()
                                    .px_3()
                                    .gap_2()
                                    .items_center()
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .bg(if is_active { bg_canvas() } else { bg_rail() })
                                    .border_r_1()
                                    .border_color(border_subtle())
                                    .when(is_active, |el| {
                                        el.child(
                                            div()
                                                .absolute()
                                                .top_0()
                                                .left_0()
                                                .right_0()
                                                .h(px(1.))
                                                .bg(text_secondary()),
                                        )
                                    })
                                    .on_mouse_down(
                                        MouseButton::Middle,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.request_close_tab(ix, EditorPane::Primary, cx);
                                        }),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.open_context_menu(
                                                ev.position,
                                                crate::state::ContextMenuTarget::EditorTab {
                                                    tab_index: ix,
                                                },
                                                cx,
                                            );
                                        }),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.assign_tab_to_focused_pane(ix);
                                        this.persist_open_tabs_session();
                                        this.refresh_current_line_blame(window, cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(tab_icon)
                                            .size(icon_sm())
                                            .text_color(tab_icon_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .whitespace_nowrap()
                                            .text_color(if is_active {
                                                text_primary()
                                            } else {
                                                text_secondary()
                                            })
                                            .child(SharedString::from(title)),
                                    )
                                    .when(is_dirty, |el| {
                                        el.child(
                                            div()
                                                .w(px(7.))
                                                .h(px(7.))
                                                .rounded(px(99.))
                                                .bg(warning()),
                                        )
                                    })
                                    .child(
                                        Button::new(("tab-close", ix))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.request_close_tab(ix, EditorPane::Primary, cx);
                                            })),
                                    )
                            })),
                    ),
            )
            .child(
                h_flex()
                    .px_2()
                    .gap_1()
                    .items_center()
                    .flex_shrink_0()
                    .when(dirty_count > 1, |el| {
                        el.child(
                            Button::new("tabs-save-all")
                                .secondary()
                                .small()
                                .label(SharedString::from(format!("Save All ({dirty_count})")))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_all_tabs(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("tabs-new-file")
                            .ghost()
                            .small()
                            .icon(LucideIcon::FilePlus)
                            .tooltip("New File (Ctrl+N)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_untitled_file(window, cx);
                            })),
                    )
                    .child(
                        Button::new("tabs-split")
                            .small()
                            .with_variant(if is_split {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .icon(Icon::new(LucideIcon::Columns2).text_color(if is_split {
                                accent()
                            } else {
                                text_muted()
                            }))
                            .tooltip("Toggle Split Editor (Ctrl+\\)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_split_editor(cx);
                            })),
                    ),
            )
    }

    fn maybe_refresh_blame_for_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((Some(file_path), _, state)) = self.focused_editor_context() else {
            return;
        };
        let cur_line = state.read(cx).cursor_position().line;
        if self.last_blame_cursor.as_ref() != Some(&(file_path.clone(), cur_line)) {
            self.last_blame_cursor = Some((file_path, cur_line));
            self.refresh_current_line_blame(window, cx);
        }
    }

    fn render_pane_content(
        &mut self,
        tab_ix_opt: Option<usize>,
        pane: EditorPane,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let Some(active_ix) = tab_ix_opt else {
            return self.render_welcome_canvas(cx).into_any_element();
        };
        if active_ix >= self.tabs.len() {
            return self.render_welcome_canvas(cx).into_any_element();
        }

        let pane_focused = self.active_pane == pane;
        let id_tag = match pane {
            EditorPane::Primary => "p1",
            EditorPane::Secondary => "p2",
        };

        // Pre-update Markdown preview cache if an active markdown editor tab has preview enabled.
        let mut md_preview_entity: Option<Entity<TextViewState>> = None;
        if let OpenTab::Editor {
            id,
            language,
            state,
            lsp_change_seq,
            ..
        } = &self.tabs[active_ix]
        {
            let tab_id = *id;
            let is_md = *language == "markdown";
            if is_md && self.markdown_preview_tabs.contains(&tab_id) {
                let seq = *lsp_change_seq;
                let needs_rebuild = self
                    .markdown_preview_cache
                    .get(&tab_id)
                    .is_none_or(|(cached_seq, _)| *cached_seq != seq);
                if needs_rebuild {
                    let md_src = state.read(cx).value().to_string();
                    let tv = cx.new(|cx| TextViewState::markdown(&md_src, cx));
                    self.markdown_preview_cache.insert(tab_id, (seq, tv.clone()));
                    md_preview_entity = Some(tv);
                } else if let Some((_, tv)) = self.markdown_preview_cache.get(&tab_id) {
                    md_preview_entity = Some(tv.clone());
                }
            }
        }

        let tab = &self.tabs[active_ix];

        match tab {
            OpenTab::Editor {
                id,
                path,
                language,
                state,
                externally_modified,
                ..
            } => {
                let tab_id = *id;
                let is_markdown = *language == "markdown";
                let md_preview_on = self.markdown_preview_tabs.contains(&tab_id);
                let csv_delim: Option<char> = path
                    .as_ref()
                    .and_then(|p| p.extension().and_then(|e| e.to_str()))
                    .and_then(|ext| match ext.to_ascii_lowercase().as_str() {
                        "csv" => Some(','),
                        "tsv" => Some('\t'),
                        _ => None,
                    });
                let csv_table_on = csv_delim.is_some() && self.csv_table_tabs.contains(&tab_id);
                let rel_breadcrumb = path
                    .as_ref()
                    .map(|p| self.compute_relative_path(p))
                    .unwrap_or_else(|| tab.title().to_string());
                let blame_text = self.current_blame.as_ref().map(|b| {
                    format!("{} · {} ({})", b.author, b.summary, b.short_sha)
                });
                let ext_mod = *externally_modified;
                let ext_path_opt = path.clone();

                // Build clickable ancestor folder segments for interactive breadcrumbs.
                let mut crumb_segments: Vec<(String, Option<PathBuf>)> = Vec::new();
                if let Some(full_p) = path {
                    let parts: Vec<&str> = rel_breadcrumb
                        .split('/')
                        .filter(|s| !s.is_empty())
                        .collect();
                    let n = parts.len();
                    for (ix_seg, seg) in parts.iter().enumerate() {
                        let levels_up = n.saturating_sub(1 + ix_seg);
                        let mut target = full_p.clone();
                        for _ in 0..levels_up {
                            if let Some(parent) = target.parent() {
                                target = parent.to_path_buf();
                            }
                        }
                        crumb_segments.push((
                            (*seg).to_string(),
                            if levels_up > 0 { Some(target) } else { None },
                        ));
                    }
                } else {
                    crumb_segments.push((rel_breadcrumb.clone(), None));
                }

                // Compute enclosing symbol for the cursor line (fast single-file outline scan).
                let enclosing_symbol: Option<String> = path.as_ref().and_then(|p| {
                    let ed_ref = state.read(cx);
                    let cur_line_1 = ed_ref.cursor_position().line as usize + 1;
                    let text_len = ed_ref.text().len();
                    if text_len == 0 || text_len > 256 * 1024 {
                        return None;
                    }
                    let src = ed_ref.value().to_string();
                    let syms = tylos_search::extract_document_symbols(p, &rel_breadcrumb, &src);
                    syms.into_iter()
                        .filter(|s| s.line <= cur_line_1)
                        .max_by_key(|s| s.line)
                        .map(|s| format!("{} {}", s.kind.label(), s.name))
                });

                v_flex()
                    .id(("editor-pane", pane as usize))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(bg_canvas())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if this.active_pane != pane {
                                this.active_pane = pane;
                                cx.notify();
                            }
                            this.maybe_refresh_blame_for_cursor(window, cx);
                        }),
                    )
                    .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, window, cx| {
                        if matches!(
                            ev.keystroke.key.as_str(),
                            "up" | "down" | "pageup" | "pagedown" | "home" | "end" | "enter"
                        ) {
                            this.maybe_refresh_blame_for_cursor(window, cx);
                        }
                    }))
                    // Interactive Breadcrumbs + Enclosing Symbol + Markdown Preview Toggle + Git Blame strip
                    .child(
                        h_flex()
                            .h(rems(1.875))
                            .px_3()
                            .bg(bg_canvas())
                            .border_b_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .overflow_hidden()
                                    .children(crumb_segments.into_iter().enumerate().map(
                                        |(cix, (seg_lbl, dir_opt))| {
                                            let is_dir = dir_opt.is_some();
                                            h_flex()
                                                .gap_1()
                                                .items_center()
                                                .flex_shrink_0()
                                                .when(cix > 0, |r| {
                                                    r.child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .text_color(text_muted())
                                                            .child("›"),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .id((
                                                            SharedString::from(format!(
                                                                "crumb-{id_tag}-{cix}"
                                                            )),
                                                            active_ix,
                                                        ))
                                                        .px_1()
                                                        .rounded(px(3.))
                                                        .text_size(text_meta())
                                                        .text_color(if pane_focused {
                                                            text_secondary()
                                                        } else {
                                                            text_muted()
                                                        })
                                                        .when(is_dir, |d| {
                                                            d.cursor_pointer()
                                                                .hover(|s| {
                                                                    s.bg(bg_elevated())
                                                                        .text_color(text_primary())
                                                                })
                                                        })
                                                        .when_some(dir_opt, |d, dir_p| {
                                                            d.on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.active_panel =
                                                                        SidebarPanel::Explorer;
                                                                    this.sidebar_visible = true;
                                                                    let mut cur =
                                                                        Some(dir_p.as_path());
                                                                    while let Some(anc) = cur {
                                                                        this.expanded_dirs.insert(
                                                                            anc.to_path_buf(),
                                                                        );
                                                                        cur = anc.parent();
                                                                    }
                                                                    this.explorer_selected_path =
                                                                        Some(dir_p.clone());
                                                                    cx.notify();
                                                                },
                                                            ))
                                                        })
                                                        .child(SharedString::from(seg_lbl)),
                                                )
                                        },
                                    ))
                                    .when_some(enclosing_symbol, |row, sym_lbl| {
                                        row.child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .child("›"),
                                        )
                                        .child(
                                            div()
                                                .id((
                                                    SharedString::from(format!(
                                                        "crumb-sym-{id_tag}"
                                                    )),
                                                    active_ix,
                                                ))
                                                .px_1p5()
                                                .rounded(px(3.))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_elevated()))
                                                .font_family(mono_font_family())
                                                .text_size(text_meta())
                                                .text_color(accent())
                                                .truncate()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_symbol_overlay(false, window, cx);
                                                }))
                                                .child(SharedString::from(sym_lbl)),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(is_markdown, |row| {
                                        row.child(
                                            Button::new((
                                                SharedString::from(format!("md-prev-{id_tag}")),
                                                active_ix,
                                            ))
                                            .small()
                                            .with_variant(if md_preview_on {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .icon(LucideIcon::Eye)
                                            .label(if md_preview_on {
                                                "Hide Preview"
                                            } else {
                                                "Preview"
                                            })
                                            .tooltip("Toggle side-by-side Markdown preview")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !this.markdown_preview_tabs.remove(&tab_id) {
                                                    this.markdown_preview_tabs.insert(tab_id);
                                                }
                                                cx.notify();
                                            })),
                                        )
                                    })
                                    .when(csv_delim.is_some(), |row| {
                                        row.child(
                                            Button::new((
                                                SharedString::from(format!("csv-tbl-{id_tag}")),
                                                active_ix,
                                            ))
                                            .small()
                                            .with_variant(if csv_table_on {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .icon(LucideIcon::Columns2)
                                            .label(if csv_table_on { "Raw Text" } else { "Table View" })
                                            .tooltip("Toggle paginated CSV/TSV Table View")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !this.csv_table_tabs.remove(&tab_id) {
                                                    this.csv_table_tabs.insert(tab_id);
                                                }
                                                cx.notify();
                                            })),
                                        )
                                    })
                                    .when_some(blame_text, |el, bt| {
                                        el.child(
                                            div()
                                                .max_w(px(260.))
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .truncate()
                                                .child(SharedString::from(bt)),
                                        )
                                    }),
                            ),
                    )
                    // External modification conflict banner
                    .when(ext_mod, |el| {
                        el.child(
                            h_flex()
                                .px_3()
                                .py_1p5()
                                .bg(accent_bg())
                                .border_b_1()
                                .border_color(border_subtle())
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(text_body())
                                        .text_color(warning())
                                        .child("File changed on disk while you have unsaved edits."),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .when_some(ext_path_opt, |r, p_cmp| {
                                            r.child(
                                                Button::new(("ext-compare", active_ix))
                                                    .secondary()
                                                    .small()
                                                    .label("Compare Diff")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            if let Some((rr, rel)) = this
                                                                .repos
                                                                .iter()
                                                                .find_map(|repo| {
                                                                    p_cmp
                                                                        .strip_prefix(
                                                                            &repo.summary.root,
                                                                        )
                                                                        .ok()
                                                                        .map(|rel| {
                                                                            (
                                                                                repo.summary
                                                                                    .root
                                                                                    .clone(),
                                                                                rel.to_string_lossy()
                                                                                    .replace(
                                                                                        '\\', "/",
                                                                                    ),
                                                                            )
                                                                        })
                                                                })
                                                            {
                                                                this.open_diff_tab(
                                                                    rr, rel, false, false, window,
                                                                    cx,
                                                                );
                                                            } else {
                                                                this.set_notice(
                                                                    "File is not in a tracked Git repo",
                                                                    true,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    )),
                                            )
                                        })
                                        .child(
                                            Button::new(("ext-reload", active_ix))
                                                .primary()
                                                .small()
                                                .label("Reload from Disk")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.reload_tab_from_disk(active_ix, window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new(("ext-keep", active_ix))
                                                .secondary()
                                                .small()
                                                .label("Keep Mine")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(OpenTab::Editor {
                                                        externally_modified,
                                                        ..
                                                    }) = this.tabs.get_mut(active_ix)
                                                    {
                                                        *externally_modified = false;
                                                    }
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    .child({
                        let st_for_menu = state.clone();
                        let editor_el = Editor::new(state)
                            .h_full()
                            .w_full()
                            .bordered(false)
                            .appearance(false)
                            .font_family(mono_font_family())
                            .text_size(rems(self.settings.font_size / 16.0))
                            .context_menu(move |menu, _, cx| {
                                let caps = st_for_menu.read(cx).context_menu_capabilities();
                                let menu = menu
                                    .menu("Inline Edit with AI (Ctrl+I)", Box::new(InlineEdit))
                                    .menu(
                                        "Add Selection to Chat (Ctrl+Alt+L)",
                                        Box::new(AddSelectionToChat),
                                    )
                                    .menu("AI: Explain Selection", Box::new(ExplainSelection))
                                    .menu("AI: Refactor Selection", Box::new(RefactorSelection))
                                    .menu("AI: Write Tests", Box::new(WriteTestsForSelection))
                                    .separator();
                                default_context_menu(menu, caps)
                            });

                        if let Some(delim) = csv_delim
                            && csv_table_on
                        {
                            let raw_csv = state.read(cx).value().to_string();
                            self.render_csv_table_view(tab_id, &raw_csv, delim, cx)
                                .into_any_element()
                        } else if let Some(tv_state) = md_preview_entity {
                            h_flex()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .child(div().flex_1().min_w_0().h_full().child(editor_el))
                                .child(div().w(px(1.)).h_full().bg(border_subtle()))
                                .child(
                                    div()
                                        .id((
                                            SharedString::from(format!("md-preview-scroll-{id_tag}")),
                                            active_ix,
                                        ))
                                        .flex_1()
                                        .min_w_0()
                                        .h_full()
                                        .overflow_y_scrollbar()
                                        .p_5()
                                        .bg(bg_canvas())
                                        .text_size(text_body())
                                        .text_color(text_primary())
                                        .child(TextView::new(&tv_state).selectable(true)),
                                )
                                .into_any_element()
                        } else {
                            editor_el.into_any_element()
                        }
                    })
                    .into_any_element()
            }

            OpenTab::Diff {
                repo_root,
                rel_path,
                staged,
                is_conflict,
                diff_state,
                mode,
                hunks,
                ..
            } => {
                let staged = *staged;
                let is_conflict = *is_conflict;
                let conflict_repo = repo_root.clone();
                let conflict_rel = rel_path.clone();
                let mode_label = match mode {
                    DiffMode::Unified => "Unified",
                    DiffMode::Split => "Split",
                    _ => "Unified",
                };
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(bg_canvas())
                    .child(
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .bg(bg_surface())
                            .border_b_1()
                            .border_color(border_subtle())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child(SharedString::from(rel_path.clone())),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(accent_bg())
                                            .text_size(text_badge())
                                            .text_color(accent())
                                            .child(if staged { "Staged Index" } else { "Working Tree" }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_center()
                                    .justify_end()
                                    .child(
                                        div()
                                            .id(("hunk-bar", active_ix))
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_x_scrollbar()
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .justify_end()
                                                    .children(hunks.iter().enumerate().map(
                                                        |(hix, hunk)| {
                                                            h_flex()
                                                                .gap_0p5()
                                                                .items_center()
                                                                .child(
                                                                    Button::new((
                                                                        SharedString::from(format!(
                                                                            "hunk-{id_tag}-{hix}"
                                                                        )),
                                                                        hix,
                                                                    ))
                                                                    .secondary()
                                                                    .small()
                                                                    .label(SharedString::from(
                                                                        format!(
                                                                            "{} #{} (L{})",
                                                                            if staged {
                                                                                "Unstage"
                                                                            } else {
                                                                                "Stage"
                                                                            },
                                                                            hix + 1,
                                                                            hunk.new_start
                                                                        ),
                                                                    ))
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.apply_diff_hunk_action(
                                                                                active_ix, hix, window, cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                                .when(!staged, |r| {
                                                                    r.child(
                                                                        Button::new((
                                                                            SharedString::from(format!(
                                                                                "hunk-undo-{id_tag}-{hix}"
                                                                            )),
                                                                            hix,
                                                                        ))
                                                                        .ghost()
                                                                        .small()
                                                                        .icon(
                                                                            Icon::new(
                                                                                LucideIcon::RotateCcw,
                                                                            )
                                                                            .size(icon_xs())
                                                                            .text_color(danger()),
                                                                        )
                                                                        .tooltip(format!(
                                                                            "Undo hunk #{} (discard change)",
                                                                            hix + 1
                                                                        ))
                                                                        .on_click(cx.listener(
                                                                            move |this,
                                                                                  _,
                                                                                  window,
                                                                                  cx| {
                                                                                this.revert_diff_hunk_action(
                                                                                    active_ix, hix,
                                                                                    window, cx,
                                                                                );
                                                                            },
                                                                        )),
                                                                    )
                                                                })
                                                        },
                                                    )),
                                            ),
                                    )
                                    .when(is_conflict, |el| {
                                        el.child(
                                            Button::new((
                                                SharedString::from(format!("conflict-save-{id_tag}")),
                                                active_ix,
                                            ))
                                            .primary()
                                            .small()
                                            .label("Save Resolved & Stage")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.save_resolved_conflict_tab(active_ix, window, cx);
                                            })),
                                        )
                                        .child(
                                            Button::new((
                                                SharedString::from(format!("conflict-ai-{id_tag}")),
                                                active_ix,
                                            ))
                                            .secondary()
                                            .small()
                                            .icon(Icon::new(LucideIcon::Sparkles).size(icon_sm()))
                                            .label("Resolve with AI")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.resolve_conflict_with_ai(
                                                    conflict_repo.clone(),
                                                    conflict_rel.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        Button::new((SharedString::from(format!("diff-mode-{id_tag}")), active_ix))
                                            .secondary()
                                            .small()
                                            .label(SharedString::from(format!("View: {mode_label}")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_diff_mode(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(Diff::new(diff_state).h_full().w_full()),
                    )
                    .into_any_element()
            }

            OpenTab::CommitDiff {
                commit,
                diff_state,
                mode,
                ..
            } => {
                let mode_label = match mode {
                    DiffMode::Unified => "Unified",
                    DiffMode::Split => "Split",
                    _ => "Unified",
                };
                let sha = commit.short_id.clone();

                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(bg_canvas())
                    .child(
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .bg(bg_surface())
                            .border_b_1()
                            .border_color(border_subtle())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(accent_bg())
                                            .font_family(mono_font_family())
                                            .text_size(text_meta())
                                            .text_color(accent())
                                            .flex_shrink_0()
                                            .child(SharedString::from(commit.short_id.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(commit.summary.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .flex_shrink_0()
                                            .child(SharedString::from(commit.author.clone())),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new((SharedString::from(format!("cdiff-copy-{id_tag}")), active_ix))
                                            .secondary()
                                            .small()
                                            .icon(LucideIcon::Copy)
                                            .label("Copy Hash")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    sha.clone(),
                                                ));
                                                this.set_notice(
                                                    format!("Copied {sha}"),
                                                    false,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new((SharedString::from(format!("cdiff-mode-{id_tag}")), active_ix))
                                            .secondary()
                                            .small()
                                            .label(SharedString::from(format!("View: {mode_label}")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_diff_mode(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(Diff::new(diff_state).h_full().w_full()),
                    )
                    .into_any_element()
            }

            OpenTab::Image {
                path,
                title,
                dimensions,
                size_bytes,
                ..
            } => {
                let img_path = path.clone();
                let open_path = path.clone();
                let rel_path = self.compute_relative_path(path);
                let size_label = if *size_bytes >= 1024 * 1024 {
                    format!("{:.2} MB", *size_bytes as f64 / (1024.0 * 1024.0))
                } else {
                    format!("{:.1} KB", (*size_bytes as f64 / 1024.0).max(0.1))
                };
                let dim_label = dimensions
                    .map(|(w, h)| format!("{w} × {h} px · {size_label}"))
                    .unwrap_or(size_label);

                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(bg_canvas())
                    .child(
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .bg(bg_surface())
                            .border_b_1()
                            .border_color(border_subtle())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(title.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(rel_path)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(bg_elevated())
                                            .font_family(mono_font_family())
                                            .text_size(text_meta())
                                            .text_color(text_secondary())
                                            .child(SharedString::from(dim_label)),
                                    )
                                    .child(
                                        Button::new((
                                            SharedString::from(format!("img-open-ext-{id_tag}")),
                                            active_ix,
                                        ))
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::ExternalLink)
                                        .label("Open External")
                                        .on_click(move |_, _, _| {
                                            #[cfg(windows)]
                                            {
                                                let _ = std::process::Command::new("cmd.exe")
                                                    .args(["/C", "start", ""])
                                                    .arg(&open_path)
                                                    .spawn();
                                            }
                                            #[cfg(target_os = "macos")]
                                            {
                                                let _ = std::process::Command::new("open")
                                                    .arg(&open_path)
                                                    .spawn();
                                            }
                                            #[cfg(all(unix, not(target_os = "macos")))]
                                            {
                                                let _ = std::process::Command::new("xdg-open")
                                                    .arg(&open_path)
                                                    .spawn();
                                            }
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id((
                                SharedString::from(format!("img-viewer-body-{id_tag}")),
                                active_ix,
                            ))
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scrollbar()
                            .p_6()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .p_3()
                                    .rounded(px(8.))
                                    .bg(bg_surface())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .shadow_md()
                                    .child(
                                        gpui_kit::img(img_path)
                                            .max_w(px(1080.))
                                            .max_h(px(720.))
                                            .object_fit(gpui_kit::ObjectFit::Contain),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_active_workspace_area(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(split_ix) = self.split_tab {
            h_resizable("tylos-editor-split")
                .child(
                    resizable_panel()
                        .size_range(px(200.)..gpui_kit::Pixels::MAX)
                        .child(self.render_pane_content(
                            self.active_tab,
                            EditorPane::Primary,
                            cx,
                        )),
                )
                .child(
                    resizable_panel()
                        .size_range(px(200.)..gpui_kit::Pixels::MAX)
                        .child(self.render_pane_content(
                            Some(split_ix),
                            EditorPane::Secondary,
                            cx,
                        )),
                )
                .into_any_element()
        } else {
            self.render_pane_content(self.active_tab, EditorPane::Primary, cx)
        }
    }

    fn render_welcome_canvas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let recents: Vec<_> = self.session.recent_workspaces.iter().take(6).cloned().collect();
        let ready_agent_names: Vec<String> = {
            let hub = self.agent_hub.read(cx);
            let chat = hub.chat_view.read(cx);
            let mut seen = HashSet::new();
            let mut names = Vec::new();
            for p in &chat.profiles {
                if p.availability.available {
                    let (clean, _) = crate::agent_chat::format_profile_display(
                        &p.profile.name,
                        p.profile.tier.label(),
                    );
                    if seen.insert(clean.clone()) {
                        names.push(clean);
                    }
                }
            }
            names
        };
        let has_ready_agents = !ready_agent_names.is_empty();
        let ready_summary = if ready_agent_names.is_empty() {
            "No AI coding CLI or API provider configured yet — connect an account in 1 click.".to_string()
        } else {
            let preview: Vec<_> = ready_agent_names.iter().take(4).cloned().collect();
            let extra = ready_agent_names.len().saturating_sub(preview.len());
            if extra > 0 {
                format!("Ready AI agents: {} +{extra} more", preview.join(" · "))
            } else {
                format!("Ready AI agents: {}", preview.join(" · "))
            }
        };

        let action_item = |id: &'static str,
                           icon: LucideIcon,
                           label: &'static str,
                           shortcut: &'static str,
                           on_click: Box<dyn Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static>| {
            h_flex()
                .id(id)
                .h(rems(2.375))
                .px_3()
                .gap_2()
                .rounded(px(7.))
                .bg(bg_surface())
                .border_1()
                .border_color(border_subtle())
                .hover(|s| s.bg(bg_elevated()).border_color(border_strong()))
                .items_center()
                .cursor_pointer()
                .on_click(on_click)
                .child(Icon::new(icon).size(icon_sm()).text_color(text_secondary()))
                .child(
                    div()
                        .text_size(text_body())
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(text_primary())
                        .child(label),
                )
                .when(!shortcut.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(text_badge())
                            .text_color(text_muted())
                            .child(shortcut),
                    )
                })
        };

        let listener_folder = cx.listener(|this, _, window, cx| {
            this.pick_and_open_folder(window, cx);
        });
        let listener_ws = cx.listener(|this, _, window, cx| {
            this.pick_and_open_workspace_file(window, cx);
        });
        let listener_new = cx.listener(|this, _, window, cx| {
            this.new_untitled_file(window, cx);
        });
        let listener_hub = cx.listener(|this, _, window, cx| {
            this.toggle_agent_hub_mode(window, cx);
        });
        let listener_import = cx.listener(|this, _, window, cx| {
            this.open_external_history_modal(window, cx);
        });

        v_flex()
            .flex_1()
            .h_full()
            .bg(bg_canvas())
            .items_center()
            .justify_center()
            .px_8()
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(46.))
                    .gap_5()
                    // Quiet Brand Wordmark + Live AI Readiness Strip
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        gpui_kit::img(tylos_logo_image())
                                            .w(rems(2.))
                                            .h(rems(2.))
                                            .rounded(px(7.)),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_display())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child("Tylos"),
                                    ),
                            )
                            // First-Run Instant Wow Strip: surfaces detected CLIs & 1-click Accounts/Import
                            .child(
                                h_flex()
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .gap_2p5()
                                    .rounded(radius_md())
                                    .bg(bg_surface())
                                    .border_1()
                                    .border_color(if has_ready_agents {
                                        border_subtle()
                                    } else {
                                        warning()
                                    })
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .w(px(7.))
                                                    .h(px(7.))
                                                    .rounded(px(99.))
                                                    .flex_shrink_0()
                                                    .bg(if has_ready_agents {
                                                        success()
                                                    } else {
                                                        warning()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_secondary())
                                                    .truncate()
                                                    .child(SharedString::from(ready_summary)),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new("welcome-accounts-cta")
                                                    .small()
                                                    .with_variant(if has_ready_agents {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    })
                                                    .icon(LucideIcon::Gauge)
                                                    .label(if has_ready_agents {
                                                        "Accounts & Quota"
                                                    } else {
                                                        "Connect AI"
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_agent_accounts_modal(None, window, cx);
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                    // Compact Inline Action Bar (including 1-click Cross-IDE History Import)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .flex_wrap()
                            .child(action_item(
                                "welcome-open-folder",
                                LucideIcon::FolderOpen,
                                "Open folder",
                                "",
                                Box::new(listener_folder),
                            ))
                            .child(action_item(
                                "welcome-open-ws",
                                LucideIcon::Folders,
                                "Open workspace",
                                "",
                                Box::new(listener_ws),
                            ))
                            .child(action_item(
                                "welcome-new-file",
                                LucideIcon::FilePlus,
                                "New file",
                                "Ctrl+N",
                                Box::new(listener_new),
                            ))
                            .child(action_item(
                                "welcome-mission-control",
                                LucideIcon::Bot,
                                "Agents",
                                "Ctrl+Shift+A",
                                Box::new(listener_hub),
                            ))
                            .child(action_item(
                                "welcome-import-history",
                                LucideIcon::Clock,
                                "Import AI chats",
                                "Ctrl+Alt+H",
                                Box::new(listener_import),
                            )),
                    )
                    // Lower 2-column grid: Recent + Shortcuts
                    .child(
                        h_flex()
                            .w_full()
                            .gap_8()
                            .items_start()
                            .pt_4()
                            .border_t_1()
                            .border_color(border_subtle())
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .pb_1()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_muted())
                                            .child("Recent"),
                                    )
                                    .children(if recents.is_empty() {
                                        vec![div()
                                            .py_1()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .child("No recent workspaces.")
                                            .into_any_element()]
                                    } else {
                                        recents
                                            .into_iter()
                                            .enumerate()
                                            .map(|(ix, path)| {
                                                let name = path
                                                    .file_name()
                                                    .and_then(|n| n.to_str())
                                                    .unwrap_or("workspace")
                                                    .to_string();
                                                let full = path.to_string_lossy().to_string();
                                                h_flex()
                                                    .id(("welcome-recent", ix))
                                                    .px_2p5()
                                                    .py_2()
                                                    .rounded(px(7.))
                                                    .gap_2p5()
                                                    .items_center()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_surface()))
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.open_workspace_path(path.clone(), window, cx);
                                                    }))
                                                    .child(
                                                        Icon::new(LucideIcon::Folder)
                                                            .size(icon_sm())
                                                            .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .gap_0p5()
                                                            .child(
                                                                div()
                                                                    .text_size(text_body())
                                                                    .text_color(text_primary())
                                                                    .truncate()
                                                                    .child(SharedString::from(name)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(text_meta())
                                                                    .text_color(text_muted())
                                                                    .truncate()
                                                                    .child(SharedString::from(full)),
                                                            ),
                                                    )
                                                    .into_any_element()
                                            })
                                            .collect()
                                    }),
                            )
                            .child(
                                v_flex()
                                    .w(rems(16.))
                                    .flex_shrink_0()
                                    .gap_2()
                                    .child(
                                        div()
                                            .pb_1()
                                            .text_size(text_meta())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_muted())
                                            .child("Shortcuts"),
                                    )
                                    .child(self.shortcut_row("Quick open", "Ctrl+P"))
                                    .child(self.shortcut_row("Command palette", "Ctrl+Shift+P"))
                                    .child(self.shortcut_row("Search workspace", "Ctrl+Shift+F"))
                                    .child(self.shortcut_row("Agent panel", "Ctrl+Shift+I"))
                                    .child(self.shortcut_row("Terminal", "Ctrl+`"))
                                    .child(self.shortcut_row("Zoom UI", "Ctrl+= / - / 0"))
                                    .child(self.shortcut_row("Split editor", "Ctrl+\\")),
                            ),
                    ),
            )
    }

    fn shortcut_row(&self, label: &'static str, keys: &'static str) -> impl IntoElement {
        h_flex()
            .w_full()
            .py_0p5()
            .items_center()
            .justify_between()
            .child(div().text_size(text_body()).text_color(text_secondary()).child(label))
            .child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded(px(5.))
                    .bg(bg_surface())
                    .text_size(text_badge())
                    .text_color(text_muted())
                    .child(keys),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ws_label = self
            .workspace
            .as_ref()
            .map(|w| w.name.clone())
            .unwrap_or_else(|| "No Workspace".to_string());

        let branch_label = self
            .repos
            .get(self.selected_repo)
            .map(|r| format!("{}: {}", r.summary.name, r.summary.branch))
            .unwrap_or_else(|| "Git: Ready".to_string());

        let (err_count, warn_count) = self.total_diagnostic_counts();
        let lsp_badge = if self.active_lsp_servers.is_empty() {
            String::new()
        } else {
            format!("LSP: {}", self.active_lsp_servers.join(", "))
        };
        let indent_label = if self.settings.hard_tabs {
            format!("Tabs: {}", self.settings.tab_size)
        } else {
            format!("Spaces: {}", self.settings.tab_size)
        };

        let (cursor_label, lang_label, eol_label) = match self
            .focused_tab_index()
            .and_then(|ix| self.tabs.get(ix))
        {
            Some(OpenTab::Editor {
                state,
                language,
                line_ending,
                ..
            }) => {
                let pos = state.read(cx).cursor_position();
                (
                    format!("Ln {}, Col {}", pos.line + 1, pos.character + 1),
                    language.to_uppercase(),
                    line_ending.label(),
                )
            }
            Some(OpenTab::Diff { mode, .. }) | Some(OpenTab::CommitDiff { mode, .. }) => (
                match mode {
                    DiffMode::Unified => "Diff Unified".to_string(),
                    DiffMode::Split => "Diff Split".to_string(),
                    _ => "Diff".to_string(),
                },
                "DIFF".to_string(),
                "LF",
            ),
            Some(OpenTab::Image { dimensions, .. }) => (
                dimensions
                    .map(|(w, h)| format!("{w}×{h}"))
                    .unwrap_or_else(|| "Image".to_string()),
                "IMAGE".to_string(),
                "BIN",
            ),
            None => (String::new(), String::new(), "UTF-8"),
        };

        h_flex()
            .h(rems(1.875))
            .w_full()
            .px_3()
            .bg(bg_rail())
            .border_t_1()
            .border_color(border_subtle())
            .items_center()
            .justify_between()
            .text_size(text_meta())
            .text_color(text_secondary())
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .min_w_0()
                    .child(
                        h_flex()
                            .id("status-agent-hub-btn")
                            .gap_1p5()
                            .items_center()
                            .cursor_pointer()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(if self.dual_mode.agent_hub_active {
                                bg_elevated()
                            } else {
                                bg_rail()
                            })
                            .hover(|s| s.bg(bg_elevated()).text_color(text_primary()))
                            .text_color(if self.agent_attention_count > 0 {
                                warning()
                            } else if self.dual_mode.agent_hub_active {
                                text_primary()
                            } else if self.agent_running_count > 0 {
                                accent()
                            } else {
                                text_secondary()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_agent_hub_mode(window, cx);
                            }))
                            .child(Icon::new(LucideIcon::Bot).size(icon_sm()))
                            .child(SharedString::from(if self.dual_mode.agent_hub_active {
                                "Agents".to_string()
                            } else if self.agent_attention_count > 0 {
                                format!("Agents · {} waiting", self.agent_attention_count)
                            } else if self.agent_running_count > 0 {
                                format!("Agents · {} active", self.agent_running_count)
                            } else {
                                "Agents".to_string()
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .px_1p5()
                            .py_0p5()
                            .child(Icon::new(LucideIcon::Folder).size(icon_sm()).text_color(text_muted()))
                            .child(SharedString::from(ws_label)),
                    )
                    .child(
                        h_flex()
                            .id("status-git-btn")
                            .gap_1p5()
                            .items_center()
                            .cursor_pointer()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(bg_elevated()).text_color(text_primary()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.exit_agent_hub_to_ide();
                                this.active_panel = SidebarPanel::SourceControl;
                                this.sidebar_visible = true;
                                cx.notify();
                            }))
                            .child(Icon::new(LucideIcon::GitBranch).size(icon_sm()))
                            .child(SharedString::from(branch_label)),
                    )
                    .when(!self.repos.is_empty(), |el| {
                        let primary_pipe = self
                            .pipelines_snapshot
                            .as_ref()
                            .and_then(|s| s.primary_pipeline());
                        let (dot_col, ci_label) = match primary_pipe {
                            Some(p) => (
                                crate::pipelines_modal::pipeline_status_color(p.status),
                                match p.status {
                                    tylos_git::PipelineStatus::Running => {
                                        format!("CI ● {} running", p.display_number())
                                    }
                                    tylos_git::PipelineStatus::Pending => {
                                        format!("CI … {} pending", p.display_number())
                                    }
                                    tylos_git::PipelineStatus::Passed => {
                                        format!("CI ✓ {}", p.display_number())
                                    }
                                    tylos_git::PipelineStatus::Warning => {
                                        format!("CI ! {}", p.display_number())
                                    }
                                    tylos_git::PipelineStatus::Failed => {
                                        format!("CI ✕ {}", p.display_number())
                                    }
                                    _ => format!("CI {}", p.display_number()),
                                },
                            ),
                            None => (text_muted(), "CI Pipelines".to_string()),
                        };
                        el.child(
                            h_flex()
                                .id("status-ci-pipeline-btn")
                                .gap_1p5()
                                .items_center()
                                .cursor_pointer()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .hover(|s| s.bg(bg_elevated()).text_color(text_primary()))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_git_pipelines_modal(window, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded(px(99.))
                                        .bg(dot_col),
                                )
                                .child(
                                    div()
                                        .text_color(if primary_pipe.is_some() {
                                            dot_col
                                        } else {
                                            text_secondary()
                                        })
                                        .child(SharedString::from(ci_label)),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .id("status-problems-btn")
                            .gap_1()
                            .items_center()
                            .cursor_pointer()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(bg_elevated()).text_color(text_primary()))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.exit_agent_hub_to_ide();
                                this.open_bottom_tab(BottomTab::Problems, window, cx);
                            }))
                            .child(
                                Icon::new(LucideIcon::CircleAlert)
                                    .size(icon_sm())
                                    .text_color(if err_count > 0 {
                                        danger()
                                    } else if warn_count > 0 {
                                        warning()
                                    } else {
                                        text_muted()
                                    }),
                            )
                            .child(SharedString::from(format!("{err_count}E {warn_count}W"))),
                    )
                    .child(
                        h_flex()
                            .id("status-terminal-btn")
                            .gap_1p5()
                            .items_center()
                            .cursor_pointer()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(bg_elevated()).text_color(text_primary()))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.dual_mode.agent_hub_active {
                                    this.exit_agent_hub_to_ide();
                                    this.open_bottom_tab(BottomTab::Terminal, window, cx);
                                } else {
                                    this.toggle_terminal(window, cx);
                                }
                            }))
                            .child(Icon::new(LucideIcon::Terminal).size(icon_sm()))
                            .child(SharedString::from(if self.terminals.is_empty() {
                                "Terminal".to_string()
                            } else {
                                format!("Terminal ({})", self.terminals.len())
                            })),
                    )
                    .when_some(
                        {
                            let running = tylos_terminal::AgentJobRegistry::global().running_count();
                            (running > 0).then_some(running)
                        },
                        |el, running| {
                            el.child(
                                h_flex()
                                    .id("status-jobs-btn")
                                    .gap_1p5()
                                    .items_center()
                                    .cursor_pointer()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(bg_elevated())
                                    .hover(|s| s.bg(bg_surface()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.exit_agent_hub_to_ide();
                                        this.open_bottom_tab(BottomTab::Jobs, window, cx);
                                    }))
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded(px(99.))
                                            .bg(success()),
                                    )
                                    .child(
                                        div()
                                            .text_color(text_primary())
                                            .child(SharedString::from(if running == 1 {
                                                "1 running job".to_string()
                                            } else {
                                                format!("{running} running jobs")
                                            })),
                                    ),
                            )
                        },
                    )
                    .when(!lsp_badge.is_empty(), |el| {
                        el.child(
                            div()
                                .text_color(accent())
                                .child(SharedString::from(lsp_badge)),
                        )
                    })
                    .when_some(self.status_notice.as_ref(), |el, (msg, is_err)| {
                        el.child(
                            div()
                                .max_w(px(360.))
                                .whitespace_nowrap()
                                .text_color(if *is_err { danger() } else { success() })
                                .truncate()
                                .child(SharedString::from(msg.clone())),
                        )
                    })
                    .when(self.status_notice.is_none(), |el| {
                        el.when_some(self.active_contextual_tip(), |el2, (tip_id, tip_msg)| {
                            el2.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(bg_surface())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .child(
                                        div()
                                            .max_w(px(300.))
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(tip_msg),
                                    )
                                    .child(
                                        div()
                                            .id("status-tip-dismiss")
                                            .px_1()
                                            .cursor_pointer()
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .hover(|s| s.text_color(text_primary()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.dismiss_feature_tip(tip_id, cx);
                                            }))
                                            .child("×"),
                                    ),
                            )
                        })
                    }),
            )
            .child({
                let quota_snap = self.active_status_bar_quota(cx);
                let quota_loading = self.account_quotas_loading;
                let (quota_label, quota_color, quota_provider) = if let Some(ref snap) = quota_snap
                {
                    let best_rem = snap.best_available_remaining_percent();
                    let all_exh = snap.all_models_exhausted();
                    let color = if all_exh {
                        danger()
                    } else if best_rem.is_some_and(|r| r <= 20) {
                        warning()
                    } else if best_rem.is_some() {
                        success()
                    } else {
                        text_secondary()
                    };
                    let pct_str = match best_rem {
                        Some(p) => format!("{p}%"),
                        None if snap.token_metrics.total_tokens > 0 => {
                            let tok = snap.token_metrics.total_tokens;
                            if tok >= 1_000_000 {
                                format!("{:.1}M tok", tok as f64 / 1_000_000.0)
                            } else if tok >= 1_000 {
                                format!("{:.1}k tok", tok as f64 / 1_000.0)
                            } else {
                                format!("{tok} tok")
                            }
                        }
                        _ => "Quota".to_string(),
                    };
                    (
                        format!("{} · {pct_str}", snap.provider.display_name()),
                        color,
                        Some(snap.provider),
                    )
                } else if quota_loading {
                    ("Quota...".to_string(), text_muted(), None)
                } else {
                    ("Accounts & Quota".to_string(), text_muted(), None)
                };

                h_flex()
                    .gap_2()
                    .items_center()
                    .text_color(text_muted())
                    .when(!self.resource_snapshot.ports.is_empty(), |el| {
                        let first_port = self.resource_snapshot.ports[0].port;
                        let extra = self.resource_snapshot.ports.len().saturating_sub(1);
                        let label = if extra > 0 {
                            format!(":{first_port} +{extra}")
                        } else {
                            format!(":{first_port}")
                        };
                        el.child(
                            Button::new("status-ports-pill")
                                .ghost()
                                .small()
                                .tooltip("Listening localhost dev servers — click to inspect or open (Ctrl+Alt+M)")
                                .label(SharedString::from(label))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_resource_manager_modal(0, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("status-resources-pill")
                            .ghost()
                            .small()
                            .tooltip("Resource Manager, RAM/Disk & Worktree Cleanup (Ctrl+Alt+M)")
                            .icon(
                                Icon::new(LucideIcon::Cpu)
                                    .size(icon_sm())
                                    .text_color(if self.resource_snapshot.disk_low_warning {
                                        danger()
                                    } else {
                                        text_muted()
                                    }),
                            )
                            .label(SharedString::from(if self.resource_snapshot.disk_low_warning {
                                format!("Low Disk {}GB", self.resource_snapshot.disk_free_gb)
                            } else if self.resource_snapshot.total_memory_mb > 0 {
                                format!(
                                    "{:.0}GB",
                                    self.resource_snapshot.used_memory_mb as f64 / 1024.0
                                )
                            } else {
                                "Sys".to_string()
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let tab = if this.resource_snapshot.disk_low_warning { 1 } else { 0 };
                                this.open_resource_manager_modal(tab, cx);
                            })),
                    )
                    .child(
                        Button::new("status-awake-pill")
                            .ghost()
                            .small()
                            .tooltip(if self.settings.keep_awake_while_agents_run {
                                "Keep Awake while agents run: ON (click to toggle)"
                            } else {
                                "Keep Awake while agents run: OFF (click to enable)"
                            })
                            .label(if tylos_workspace::is_keep_awake_active() {
                                "Awake●"
                            } else if self.settings.keep_awake_while_agents_run {
                                "Awake"
                            } else {
                                "Sleep OK"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.execute_palette_command("toggle_keep_awake", window, cx);
                            })),
                    )
                    .when(self.settings.coding_pet_enabled, |el| {
                        let (face, tip) = self.coding_pet_face();
                        el.child(
                            Button::new("status-pet-pill")
                                .ghost()
                                .small()
                                .tooltip(tip)
                                .label(face)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_floating_dashboard(cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("status-fim-pill")
                            .ghost()
                            .small()
                            .tooltip(if self.settings.inline_completion_enabled {
                                "Tab AI inline ghost-text completions: ON (click to toggle)"
                            } else {
                                "Tab AI inline ghost-text completions: OFF (click to enable)"
                            })
                            .label(if self.settings.inline_completion_enabled {
                                "Tab AI"
                            } else {
                                "Tab AI off"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.inline_completion_enabled =
                                    !this.settings.inline_completion_enabled;
                                let _ = save_settings(&this.settings);
                                this.sync_shared_settings();
                                let enabled = this.settings.inline_completion_enabled;
                                if enabled && crate::lsp_bridge::resolve_inline_ai_provider(&this.settings).is_none() {
                                    this.settings_tab = crate::state::SettingsTab::Providers;
                                    this.overlay = OverlayMode::Settings;
                                    this.set_notice(
                                        "Tab AI enabled — add a Coding Provider to start inline completions",
                                        false,
                                        cx,
                                    );
                                } else {
                                    this.set_notice(
                                        if enabled {
                                            "Tab AI inline completions enabled"
                                        } else {
                                            "Tab AI inline completions disabled"
                                        },
                                        false,
                                        cx,
                                    );
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("status-quota-pill")
                            .ghost()
                            .small()
                            .tooltip("Open Agent Accounts & Live Token Quota")
                            .icon(
                                Icon::new(
                                    if quota_snap.as_ref().is_some_and(|s| s.all_models_exhausted())
                                    {
                                        LucideIcon::ShieldAlert
                                    } else {
                                        LucideIcon::Gauge
                                    },
                                )
                                .size(icon_sm())
                                .text_color(quota_color),
                            )
                            .label(SharedString::from(quota_label))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_agent_accounts_modal(quota_provider, window, cx);
                            })),
                    )
                    .child(
                        Button::new("status-ui-scale-pill")
                            .ghost()
                            .small()
                            .tooltip("Interface Scale (Ctrl+= / Ctrl+- / Ctrl+0) — click to adjust")
                            .label(SharedString::from(format!(
                                "{:.0}%",
                                self.settings.clamped_ui_scale() * 100.0
                            )))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.settings_tab = crate::state::SettingsTab::General;
                                this.open_settings_modal(window, cx);
                            })),
                    )
                    .when(!cursor_label.is_empty(), |el| {
                        el.child(
                            Button::new("status-cursor-pill")
                                .ghost()
                                .small()
                                .tooltip("Go to Line / Column (Ctrl+G)")
                                .label(SharedString::from(cursor_label))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_goto_line_modal(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("status-indent-pill")
                            .ghost()
                            .small()
                            .tooltip("Click to toggle Spaces / Tabs indentation")
                            .label(SharedString::from(indent_label))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.hard_tabs = !this.settings.hard_tabs;
                                let _ = save_settings(&this.settings);
                                this.apply_editor_settings_to_open_tabs(cx);
                                this.set_notice(
                                    if this.settings.hard_tabs {
                                        format!("Indentation: Tabs ({})", this.settings.tab_size)
                                    } else {
                                        format!("Indentation: Spaces ({})", this.settings.tab_size)
                                    },
                                    false,
                                    cx,
                                );
                            })),
                    )
                    .when(!lang_label.is_empty(), |el| {
                        el.child(SharedString::from(lang_label))
                    })
                    .child(
                        Button::new("status-eol-pill")
                            .ghost()
                            .small()
                            .tooltip("Click to switch active file line ending (LF / CRLF)")
                            .label(eol_label)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(ix) = this.focused_tab_index()
                                    && let Some(OpenTab::Editor {
                                        line_ending,
                                        is_dirty,
                                        ..
                                    }) = this.tabs.get_mut(ix)
                                {
                                    *line_ending = match *line_ending {
                                        tylos_editor::LineEnding::Lf => tylos_editor::LineEnding::Crlf,
                                        tylos_editor::LineEnding::Crlf => tylos_editor::LineEnding::Lf,
                                    };
                                    let lbl = line_ending.label();
                                    *is_dirty = true;
                                    this.set_notice(
                                        format!("Switched active file line ending to {lbl}"),
                                        false,
                                        cx,
                                    );
                                    cx.notify();
                                }
                            })),
                    )
            })
    }

    fn exit_agent_hub_to_ide(&mut self) {
        if self.dual_mode.agent_hub_active {
            self.dual_mode.agent_hub_active = false;
            self.settings.workspace_mode_agent_hub = false;
            let settings_to_save = self.settings.clone();
            self.tokio_rt.spawn_blocking(move || {
                let _ = save_settings(&settings_to_save);
            });
        }
    }

    pub fn toggle_agent_hub_mode(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let active = self.dual_mode.toggle_agent_hub();
        self.settings.workspace_mode_agent_hub = active;
        let settings_to_save = self.settings.clone();
        self.tokio_rt.spawn_blocking(move || {
            let _ = save_settings(&settings_to_save);
        });
        cx.notify();
    }

    pub fn toggle_ai_drawer_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opened = self.dual_mode.toggle_ai_drawer();
        if opened {
            self.agent_hub.update(cx, |hub, cx| {
                hub.focus_composer(window, cx);
            });
        }
        cx.notify();
    }

    fn compute_active_editor_file(&self) -> Option<(String, PathBuf)> {
        let ix = self.focused_tab_index()?;
        let path = self.tabs.get(ix)?.path()?.clone();
        let rel = self
            .workspace
            .as_ref()
            .and_then(|ws| {
                ws.roots.iter().find_map(|root| {
                    path.strip_prefix(&root.path).ok().map(|r| {
                        let norm = r.to_string_lossy().replace('\\', "/");
                        if ws.roots.len() > 1 {
                            format!("{}/{norm}", root.name)
                        } else {
                            norm
                        }
                    })
                })
            })
            .unwrap_or_else(|| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string()
            });
        Some((rel, path))
    }

    fn sync_active_editor_file_to_agent_hub(&mut self, cx: &mut Context<Self>) {
        let next = self.compute_active_editor_file();
        if self.last_synced_active_editor_file != next {
            self.last_synced_active_editor_file = next.clone();
            self.agent_hub.update(cx, |hub, cx| {
                hub.set_active_editor_file(next, cx);
            });
        }
    }

    pub fn open_worktree_in_editor(
        &mut self,
        worktree_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.iter().any(|t| t.is_dirty()) {
            self.pending_confirm = Some(PendingConfirm::OpenWorktreeInEditor { worktree_path });
            cx.notify();
            return;
        }
        self.force_open_worktree_in_editor(worktree_path, false, window, cx);
    }

    pub fn force_open_worktree_in_editor(
        &mut self,
        worktree_path: PathBuf,
        discard_dirty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if discard_dirty {
            while !self.tabs.is_empty() {
                self.force_close_tab(0, cx);
            }
        } else {
            self.close_all_clean_tabs(cx);
        }

        // Re-scope LSP asynchronously without blocking the GPUI UI thread.
        let mgr = Arc::clone(&self.lsp_manager);
        self.tokio_rt.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(800), mgr.shutdown_all()).await;
        });
        self.diagnostics_by_file.clear();
        if let Ok(mut cache) = self.diagnostics_cache.write() {
            cache.clear();
        }
        self.active_lsp_servers.clear();

        self.dual_mode.agent_hub_active = false;
        self.settings.workspace_mode_agent_hub = false;
        let settings_to_save = self.settings.clone();
        self.tokio_rt.spawn_blocking(move || {
            let _ = save_settings(&settings_to_save);
        });

        self.open_workspace_path_inner(worktree_path, false, window, cx);
        cx.notify();
    }
}

impl Render for TylosAppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_active_editor_file_to_agent_hub(cx);

        let total_git_changes: usize = self
            .repos
            .iter()
            .map(|r| r.staged.len() + r.unstaged.len())
            .sum();

        let sidebar_content = match self.active_panel {
            SidebarPanel::Explorer => self.render_explorer_panel(window, cx).into_any_element(),
            SidebarPanel::Search => self.render_search_panel(window, cx).into_any_element(),
            SidebarPanel::SourceControl => self.render_git_panel(window, cx).into_any_element(),
            SidebarPanel::Debug => self.render_debug_panel(window, cx).into_any_element(),
            SidebarPanel::Extensions => self.render_extensions_panel(window, cx).into_any_element(),
        };

        let overlay = self.render_overlay(window, cx);
        let pending_confirm = self.render_pending_confirm(cx);
        let context_menu = self.render_context_menu(window, cx);
        let fs_prompt = self.render_fs_prompt(cx);

        let ai_drawer_elem = if !self.dual_mode.agent_hub_active && self.dual_mode.ai_drawer_visible {
            Some(self.agent_hub.update(cx, |hub, cx| hub.render_ai_drawer(window, cx)))
        } else {
            None
        };

        let is_explorer_ws = self.active_panel == SidebarPanel::Explorer && self.workspace.is_some();
        let sidebar_title = if is_explorer_ws {
            self.workspace
                .as_ref()
                .map(|w| w.name.clone())
                .unwrap_or_else(|| self.active_panel.title().to_string())
        } else {
            self.active_panel.title().to_string()
        };
        let explorer_root_count = self.workspace.as_ref().map(|w| w.roots.len()).unwrap_or(0);

        let main_workspace_content = if self.dual_mode.agent_hub_active {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.agent_hub.clone())
                .into_any_element()
        } else {
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                // Activity Bar (52px scaled, non-shrinking)
                .child(
                    v_flex()
                        .w(rems(3.25))
                        .flex_shrink_0()
                        .h_full()
                        .bg(bg_rail())
                        .border_r_1()
                        .border_color(border_subtle())
                        .py_2()
                        .justify_between()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(self.activity_button(
                                    "nav-explorer",
                                    LucideIcon::FolderOpen,
                                    SidebarPanel::Explorer,
                                    "Explorer",
                                    0,
                                    cx,
                                ))
                                .child(self.activity_button(
                                    "nav-search",
                                    LucideIcon::Search,
                                    SidebarPanel::Search,
                                    "Search & Replace (Ctrl+Shift+F)",
                                    0,
                                    cx,
                                ))
                                .child(self.activity_button(
                                    "nav-git",
                                    LucideIcon::GitBranch,
                                    SidebarPanel::SourceControl,
                                    "Multi-Repo Source Control (Ctrl+Shift+G)",
                                    total_git_changes,
                                    cx,
                                ))
                                .child(self.activity_button(
                                    "nav-debug",
                                    LucideIcon::Play,
                                    SidebarPanel::Debug,
                                    "Run & Debug (F5)",
                                    if self.dap_running { 1 } else { 0 },
                                    cx,
                                ))
                                .child(self.activity_button(
                                    "nav-extensions",
                                    LucideIcon::Blocks,
                                    SidebarPanel::Extensions,
                                    "Extensions",
                                    0,
                                    cx,
                                )),
                        )
                        .child(
                            v_flex()
                                .gap_0p5()
                                .items_center()
                                .child(
                                    div()
                                        .w_full()
                                        .h(rems(2.75))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Button::new("nav-palette")
                                                .ghost()
                                                .tooltip("Command Palette (Ctrl+Shift+P)")
                                                .icon(
                                                    Icon::new(LucideIcon::Command)
                                                        .size(icon_md())
                                                        .text_color(text_muted()),
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_command_palette(window, cx);
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(rems(2.75))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Button::new("nav-settings")
                                                .ghost()
                                                .tooltip("Settings (Ctrl+,)")
                                                .icon(
                                                    Icon::new(LucideIcon::Settings)
                                                        .size(icon_md())
                                                        .text_color(text_muted()),
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_settings_modal(window, cx);
                                                })),
                                        ),
                                ),
                        ),
                )
                // Resizable Sidebar + Main Area + Optional Right AI Drawer (constrained flex_1 min_w_0)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_hidden()
                        .child(
                            h_resizable("tylos-main-split")
                                .child(
                                    resizable_panel()
                                        .visible(self.sidebar_visible)
                                        .size(scaled_px(300.))
                                        .size_range(scaled_px(220.)..scaled_px(560.))
                                        .fixed()
                                        .child(
                                            v_flex()
                                                .size_full()
                                                .bg(bg_sidebar())
                                                .border_r_1()
                                                .border_color(border_subtle())
                                                .child(
                                                    h_flex()
                                                        .h(rems(2.5))
                                                        .px_3()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .border_b_1()
                                                        .border_color(border_subtle())
                                                        .child(
                                                            h_flex()
                                                                .min_w_0()
                                                                .flex_1()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .child(
                                                                    div()
                                                                        .text_size(text_body())
                                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                        .text_color(if is_explorer_ws {
                                                                            text_primary()
                                                                        } else {
                                                                            text_secondary()
                                                                        })
                                                                        .truncate()
                                                                        .child(SharedString::from(sidebar_title)),
                                                                )
                                                                .when(is_explorer_ws && explorer_root_count > 1, |el| {
                                                                    el.child(
                                                                        div()
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded(px(4.))
                                                                            .bg(bg_surface())
                                                                            .text_size(text_badge())
                                                                            .text_color(text_muted())
                                                                            .flex_shrink_0()
                                                                            .child(format!("{explorer_root_count}")),
                                                                    )
                                                                }),
                                                        )
                                                        .when(is_explorer_ws, |el| {
                                                            let filter_active = self.explorer_filter_open
                                                                || !self.explorer_filter_query.trim().is_empty();
                                                            el.child(
                                                                h_flex()
                                                                    .gap(px(1.))
                                                                    .items_center()
                                                                    .flex_shrink_0()
                                                                    .child(
                                                                        Button::new("exp-new-file")
                                                                            .ghost()
                                                                            .small()
                                                                            .tooltip("New File...")
                                                                            .icon(LucideIcon::FilePlus)
                                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                                if let Some(dir) = this.resolve_explorer_target_dir() {
                                                                                    this.start_fs_prompt(
                                                                                        crate::state::FsPromptState::NewFile { parent_dir: dir },
                                                                                        window,
                                                                                        cx,
                                                                                    );
                                                                                }
                                                                            })),
                                                                    )
                                                                    .child(
                                                                        Button::new("exp-new-folder")
                                                                            .ghost()
                                                                            .small()
                                                                            .tooltip("New Folder...")
                                                                            .icon(LucideIcon::FolderPlus)
                                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                                if let Some(dir) = this.resolve_explorer_target_dir() {
                                                                                    this.start_fs_prompt(
                                                                                        crate::state::FsPromptState::NewFolder { parent_dir: dir },
                                                                                        window,
                                                                                        cx,
                                                                                    );
                                                                                }
                                                                            })),
                                                                    )
                                                                    .child(
                                                                        Button::new("exp-filter-toggle")
                                                                            .ghost()
                                                                            .small()
                                                                            .tooltip("Filter & Explorer Tools")
                                                                            .icon(
                                                                                Icon::new(LucideIcon::ListFilter)
                                                                                    .text_color(if filter_active {
                                                                                        accent()
                                                                                    } else {
                                                                                        text_muted()
                                                                                    }),
                                                                            )
                                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                                this.explorer_filter_open = !this.explorer_filter_open;
                                                                                if this.explorer_filter_open {
                                                                                    this.explorer_filter_input.update(cx, |inp, cx| {
                                                                                        inp.focus(window, cx);
                                                                                    });
                                                                                } else {
                                                                                    this.explorer_filter_query.clear();
                                                                                    this.explorer_filter_input.update(cx, |inp, cx| {
                                                                                        inp.set_value("", window, cx);
                                                                                    });
                                                                                }
                                                                                cx.notify();
                                                                            })),
                                                                    )
                                                                    .child(
                                                                        Button::new("exp-collapse-all")
                                                                            .ghost()
                                                                            .small()
                                                                            .tooltip("Collapse All Folders")
                                                                            .icon(LucideIcon::ChevronsDownUp)
                                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                                this.expanded_dirs.clear();
                                                                                this.explorer_hovered_path = None;
                                                                                cx.notify();
                                                                            })),
                                                                    )
                                                                    .child(
                                                                        Button::new("exp-refresh")
                                                                            .ghost()
                                                                            .small()
                                                                            .tooltip("Refresh Explorer")
                                                                            .icon(LucideIcon::RefreshCw)
                                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                                this.dir_cache.clear();
                                                                                this.reindex_workspace_files(cx);
                                                                                cx.notify();
                                                                            })),
                                                                    ),
                                                            )
                                                        })
                                                        .when(self.active_panel == SidebarPanel::SourceControl, |el| {
                                                            let is_tree = self.git_tree_view;
                                                            let busy = self.git_busy;
                                                            el.child(
                                                                h_flex()
                                                                    .gap(px(1.))
                                                                    .items_center()
                                                                    .flex_shrink_0()
                                                                    .child(
                                                                        Button::new("git-hdr-view-mode")
                                                                            .ghost()
                                                                            .small()
                                                                            .tooltip(if is_tree {
                                                                                "View Changes as Compact List"
                                                                            } else {
                                                                                "View Changes as Folder Tree"
                                                                            })
                                                                            .icon(if is_tree {
                                                                                LucideIcon::List
                                                                            } else {
                                                                                LucideIcon::ListTree
                                                                            })
                                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                                this.git_tree_view = !this.git_tree_view;
                                                                                this.git_hovered_file = None;
                                                                                cx.notify();
                                                                            })),
                                                                    )
                                                                    .child(
                                                                        Button::new("git-hdr-refresh")
                                                                            .ghost()
                                                                            .small()
                                                                            .loading(busy)
                                                                            .tooltip("Refresh All Repositories")
                                                                            .icon(LucideIcon::RefreshCw)
                                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                                this.refresh_all_repos(window, cx);
                                                                            })),
                                                                    ),
                                                            )
                                                        }),
                                                )
                                                .child(sidebar_content),
                                        ),
                                )
                                .child(
                                    resizable_panel()
                                        .size_range(scaled_px(300.)..gpui_kit::Pixels::MAX)
                                        .child(
                                            v_resizable("tylos-editor-terminal-split")
                                                .child(
                                                    resizable_panel()
                                                        .size_range(scaled_px(180.)..gpui_kit::Pixels::MAX)
                                                        .child(
                                                            v_flex()
                                                                .size_full()
                                                                .min_w_0()
                                                                .child(self.render_tab_bar(cx))
                                                                .child(
                                                                    self.render_active_workspace_area(cx),
                                                                ),
                                                        ),
                                                )
                                                .child(
                                                    resizable_panel()
                                                        .visible(self.terminal_visible)
                                                        .size(scaled_px(300.))
                                                        .size_range(scaled_px(150.)..scaled_px(720.))
                                                        .fixed()
                                                        .child(self.render_bottom_panel(window, cx)),
                                                ),
                                        ),
                                )
                                .child(
                                    resizable_panel()
                                        .visible(ai_drawer_elem.is_some())
                                        .size(scaled_px(440.))
                                        .size_range(scaled_px(340.)..scaled_px(720.))
                                        .fixed()
                                        .when_some(ai_drawer_elem, |p, el| p.child(el)),
                                ),
                        ),
                )
                .into_any_element()
        };

        v_flex()
            .id("tylos-root")
            .track_focus(&self.root_focus)
            .size_full()
            .relative()
            .bg(bg_canvas())
            .text_color(text_primary())
            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, window, cx| {
                this.handle_external_file_drop(paths.paths(), window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReopenClosedTab, window, cx| {
                this.reopen_closed_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewFile, window, cx| {
                this.new_untitled_file(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenFile, window, cx| {
                this.open_file_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveFile, window, cx| {
                this.save_active_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveAs, window, cx| {
                if let Some(ix) = this.focused_tab_index() {
                    this.save_tab_as(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SaveAll, window, cx| {
                this.save_all_tabs(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, _, cx| {
                if let Some(ix) = this.focused_tab_index() {
                    let pane = this.active_pane;
                    this.request_close_tab(ix, pane, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CloseAllTabs, _, cx| {
                this.close_all_clean_tabs(cx);
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.switch_tab_relative(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.switch_tab_relative(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuickOpen, window, cx| {
                this.open_quick_open(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoToLine, window, cx| {
                this.open_goto_line_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitEditor, _, cx| {
                this.toggle_split_editor(cx);
            }))
            .on_action(cx.listener(|this, _: &FocusExplorer, _, cx| {
                this.active_panel = SidebarPanel::Explorer;
                this.sidebar_visible = true;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.active_panel = SidebarPanel::Search;
                this.sidebar_visible = true;
                this.search_input.update(cx, |inp, cx| inp.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusReplace, window, cx| {
                this.active_panel = SidebarPanel::Search;
                this.sidebar_visible = true;
                this.replace_input.update(cx, |inp, cx| inp.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusGit, window, cx| {
                this.active_panel = SidebarPanel::SourceControl;
                this.sidebar_visible = true;
                this.refresh_all_repos(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusDebug, _, cx| {
                this.active_panel = SidebarPanel::Debug;
                this.sidebar_visible = true;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusExtensions, _, cx| {
                this.active_panel = SidebarPanel::Extensions;
                this.sidebar_visible = true;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &GenerateAiCommit, window, cx| {
                this.active_panel = SidebarPanel::SourceControl;
                this.sidebar_visible = true;
                this.generate_ai_commit_for_selected_repo(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleAgentHub, window, cx| {
                this.toggle_agent_hub_mode(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleAiDrawer, window, cx| {
                this.toggle_ai_drawer_panel(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenExternalHistory, window, cx| {
                this.open_external_history_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenJumpPalette, window, cx| {
                this.open_jump_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenResourceManager, _, cx| {
                this.open_resource_manager_modal(0, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleFloatingDashboard, _, cx| {
                this.toggle_floating_dashboard(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenGitPipelines, window, cx| {
                this.open_git_pipelines_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &InlineEdit, window, cx| {
                this.open_inline_edit(window, cx);
            }))
            .on_action(cx.listener(|this, _: &AddSelectionToChat, window, cx| {
                this.send_selection_to_ai(None, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ExplainSelection, window, cx| {
                this.send_selection_to_ai(Some("Explain what this code does clearly and concisely:"), true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RefactorSelection, window, cx| {
                this.send_selection_to_ai(Some("Suggest a cleaner, more idiomatic refactoring for this code:"), true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &WriteTestsForSelection, window, cx| {
                this.send_selection_to_ai(Some("Write comprehensive unit tests covering edge cases for this code:"), true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoToSymbol, window, cx| {
                this.open_symbol_overlay(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoToWorkspaceSymbol, window, cx| {
                this.open_symbol_overlay(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar_visible = !this.sidebar_visible;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleBottomPanel, window, cx| {
                this.toggle_terminal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| {
                this.toggle_bottom_tab_panel(BottomTab::Terminal, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleProblems, window, cx| {
                this.toggle_bottom_tab_panel(BottomTab::Problems, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleOutput, window, cx| {
                this.toggle_bottom_tab_panel(BottomTab::Output, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDebugConsole, window, cx| {
                this.toggle_bottom_tab_panel(BottomTab::DebugConsole, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSoftWrap, window, cx| {
                this.toggle_soft_wrap(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.adjust_ui_scale(Some(0.10), cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.adjust_ui_scale(Some(-0.10), cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.adjust_ui_scale(None, cx);
            }))
            .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
                this.spawn_terminal_tab(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FormatDocument, window, cx| {
                this.format_active_document(window, cx);
            }))
            .on_action(cx.listener(|this, _: &RenameSymbol, window, cx| {
                this.open_rename_symbol_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindReferences, window, cx| {
                this.find_references_at_cursor(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorCopyLineOrSelection, _, cx| {
                this.editor_copy_line_or_selection(cx);
            }))
            .on_action(cx.listener(|this, _: &EditorCutLineOrSelection, window, cx| {
                this.editor_cut_line_or_selection(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorPasteSmart, window, cx| {
                this.editor_paste_smart(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorDeleteLine, window, cx| {
                this.editor_delete_line(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorDuplicateLineDown, window, cx| {
                this.editor_duplicate_line(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorDuplicateLineUp, window, cx| {
                this.editor_duplicate_line(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorMoveLineUp, window, cx| {
                this.editor_move_line(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorMoveLineDown, window, cx| {
                this.editor_move_line(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorToggleLineComment, window, cx| {
                this.editor_toggle_line_comment(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorInsertLineBelow, window, cx| {
                this.editor_insert_line_below(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorInsertLineAbove, window, cx| {
                this.editor_insert_line_above(window, cx);
            }))
            .on_action(cx.listener(|this, _: &EditorSelectLine, _, cx| {
                this.editor_select_line(cx);
            }))
            .on_action(cx.listener(|this, _: &EditorAddNextOccurrence, _, cx| {
                this.editor_add_next_occurrence(cx);
            }))
            .on_action(cx.listener(|this, _: &EditorSelectAllOccurrences, _, cx| {
                this.editor_select_all_occurrences(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleBreakpoint, window, cx| {
                this.toggle_breakpoint_at_cursor(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DebugStartContinue, window, cx| {
                this.debug_start_or_continue(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DebugStepOver, window, cx| {
                this.debug_step("next", window, cx);
            }))
            .on_action(cx.listener(|this, _: &DebugStepInto, window, cx| {
                this.debug_step("in", window, cx);
            }))
            .on_action(cx.listener(|this, _: &DebugStepOut, window, cx| {
                this.debug_step("out", window, cx);
            }))
            .on_action(cx.listener(|this, _: &DebugStop, window, cx| {
                this.debug_stop(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                if this.inline_edit.is_some() {
                    this.reject_inline_edit(window, cx);
                } else if this.pending_confirm.take().is_some() {
                    cx.notify();
                } else if this.context_menu.take().is_some() {
                    cx.notify();
                } else if this.fs_prompt.take().is_some() {
                    cx.notify();
                } else if this.overlay != OverlayMode::None {
                    this.overlay = OverlayMode::None;
                    cx.notify();
                }
            }))
            // Custom Precision TitleBar
            .child(self.render_title_bar(cx))
            // Main workspace row: either Mission Control Agent Hub or IDE Code + Right AI Drawer
            .child(main_workspace_content)
            // Bottom Status Bar
            .child(self.render_status_bar(cx))
            // Inline AI Edit Floating Bar (Ctrl+I)
            .when_some(self.render_inline_edit_bar(cx), |this, bar| this.child(bar))
            // Modal Overlay (Quick Open / Command Palette / Go to Line / Rename / Settings)
            .when_some(overlay, |this, modal| this.child(modal))
            // Confirmation Modal (Unsaved Close / Discard Git / Replace All)
            .when_some(pending_confirm, |this, modal| this.child(modal))
            // Filesystem Prompt Modal (New File / New Folder / Rename / Delete)
            .when_some(fs_prompt, |this, modal| this.child(modal))
            // Right-Click Context Menu
            .when_some(context_menu, |this, menu| this.child(menu))
            // Floating Toast Stack — ALWAYS rendered last so modal errors & notices float ABOVE modal backdrops
            .when_some(
                {
                    let weak = cx.entity().downgrade();
                    crate::primitives::render_toast_stack(
                        &self.toasts,
                        Rc::new(move |tid, _window, cx| {
                            let _ = weak.update(cx, |view, cx| view.dismiss_toast(tid, cx));
                        }),
                    )
                },
                |this, toast_layer| this.child(toast_layer),
            )
    }
}

/// Resolves the initial directory for native Save/Save As dialogs:
/// 1. Existing parent directory of the tab's path, if any
/// 2. Existing first workspace root, if any
/// 3. Caller-supplied fallback directory
pub(crate) fn resolve_save_dialog_dir(
    tab_path: Option<&Path>,
    workspace_roots: &[PathBuf],
    fallback_dir: PathBuf,
) -> PathBuf {
    if let Some(parent) = tab_path.and_then(|p| p.parent())
        && parent.is_dir()
    {
        return parent.to_path_buf();
    }
    if let Some(root) = workspace_roots.first()
        && root.is_dir()
    {
        return root.clone();
    }
    fallback_dir
}

#[cfg(test)]
mod dialog_dir_tests {
    use super::resolve_save_dialog_dir;
    use std::path::PathBuf;

    #[test]
    fn prefers_existing_parent_then_workspace_root_then_fallback() {
        let base = std::env::temp_dir().join(format!(
            "tylos_dialog_dir_test_{}",
            std::process::id()
        ));
        let ws_root = base.join("ws");
        let file_dir = base.join("sub");
        let _ = std::fs::create_dir_all(&ws_root);
        let _ = std::fs::create_dir_all(&file_dir);

        let file_path = file_dir.join("note.txt");
        let fallback = PathBuf::from(".");

        assert_eq!(
            resolve_save_dialog_dir(Some(&file_path), &[ws_root.clone()], fallback.clone()),
            file_dir
        );
        assert_eq!(
            resolve_save_dialog_dir(None, &[ws_root.clone()], fallback.clone()),
            ws_root
        );
        let missing = base.join("nonexistent_dir");
        assert_eq!(
            resolve_save_dialog_dir(None, &[missing], fallback.clone()),
            fallback
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
