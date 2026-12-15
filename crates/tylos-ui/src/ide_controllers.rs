//! Asynchronous IDE controllers for LSP, DAP debugging, Task execution,
//! Extensions loading, Workspace File Watcher, Git Gutter/Stash/Blame, and Themes.

use crate::lsp_bridge::{
    apply_diagnostics_to_editor, build_diag_overview_decorations, build_git_gutter_decorations,
    resolve_workspace_root_for_file,
};
use crate::state::{BottomTab, OpenTab, OverlayMode, ReferenceHit, TylosAppView};
use crate::theme::apply_theme_and_typography;
use futures_channel::mpsc;
use futures_util::StreamExt as _;
use gpui_kit::component::input::{RopeExt as _, TabSize};
use gpui_kit::{Context, Window};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tylos_debug::{
    DapClient, DapEvent, builtin_dap_adapters, discover_workspace_tasks, load_all_extensions,
};
use tylos_editor::{file_mtime, load_text_file};
use tylos_git::{
    blame_line, get_file_gutter_changes, resolve_conflict, stash_apply, stash_drop, stash_pop,
    stash_push,
};
use tylos_lsp::{DiagnosticsUpdate, LanguageServerSpec, uri_to_path};
use tylos_workspace::WorkspaceWatcher;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

impl TylosAppView {
    // =========================================================================
    // Theme & Editor Settings Sync
    // =========================================================================

    pub fn apply_active_theme_and_notify(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut custom_themes = Vec::new();
        for ext in &self.loaded_extensions {
            custom_themes.extend(ext.manifest.themes.clone());
        }
        apply_theme_and_typography(&self.settings, &custom_themes, cx);
        cx.notify();
    }

    pub fn apply_editor_settings_to_open_tabs(&mut self, cx: &mut Context<Self>) {
        let tab = TabSize {
            tab_size: self.settings.tab_size.max(1),
            hard_tabs: self.settings.hard_tabs,
        };
        for t in &self.tabs {
            if let OpenTab::Editor { state, .. } = t {
                state.update(cx, |ed, cx| {
                    ed.set_tab_size(tab, cx);
                });
            }
        }
        cx.notify();
    }

    // =========================================================================
    // Extensions & Workspace Tasks Discovery
    // =========================================================================

    pub fn refresh_tasks_and_extensions(&mut self, cx: &mut Context<Self>) {
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let exts = load_all_extensions(&roots);
        let default_cwd = self.preferred_terminal_cwd();

        let mut ext_tasks = Vec::new();
        let mut ext_lsp = Vec::new();
        let mut merged_keys = self.settings.custom_keybindings.clone();
        for ext in &exts {
            ext_tasks.extend(ext.to_task_specs(&default_cwd));
            for (action_id, binding) in &ext.manifest.keybindings {
                merged_keys
                    .entry(action_id.clone())
                    .or_insert_with(|| binding.clone());
            }
            for srv in &ext.manifest.lsp_servers {
                ext_lsp.push(LanguageServerSpec {
                    id: srv.id.clone(),
                    display_name: srv
                        .display_name
                        .clone()
                        .unwrap_or_else(|| srv.id.clone()),
                    languages: srv.languages.clone(),
                    command: srv.command.clone(),
                    args: srv.args.clone(),
                    fallback_commands: Vec::new(),
                });
            }
        }

        let tasks = discover_workspace_tasks(&roots, &ext_tasks);
        let launch_configs = tylos_debug::discover_launch_configs(&roots);
        self.loaded_extensions = exts;
        self.discovered_tasks = tasks;
        self.launch_configs = launch_configs;
        if self
            .selected_launch_config
            .is_some_and(|ix| ix >= self.launch_configs.len())
        {
            self.selected_launch_config = None;
        }
        crate::actions::register_keybindings_with_overrides(cx, &merged_keys);

        let mgr = Arc::clone(&self.lsp_manager);
        let overrides = self.settings.lsp_servers.clone();
        self.tokio_rt.spawn(async move {
            mgr.reload_registry(&overrides, &ext_lsp).await;
        });

        cx.notify();
    }

    // =========================================================================
    // Workspace File Watcher
    // =========================================================================

    pub fn start_workspace_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._watcher = None;
        let Some(ws) = &self.workspace else {
            return;
        };
        let roots: Vec<PathBuf> = ws.roots.iter().map(|r| r.path.clone()).collect();
        match WorkspaceWatcher::start(&roots) {
            Ok((watcher, mut rx)) => {
                self._watcher = Some(watcher);
                cx.spawn_in(window, async move |this, cx| {
                    while let Some(paths) = rx.next().await {
                        let ok = this
                            .update_in(cx, |view, window, cx| {
                                view.handle_watched_paths(paths, window, cx);
                            })
                            .is_ok();
                        if !ok {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(err) => {
                tracing::warn!("WorkspaceWatcher failed to start: {err}");
            }
        }
    }

    pub fn handle_watched_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        self.dir_cache.clear();

        // Notify running LSP servers about external file edits, creations, and deletions.
        let lsp_mgr = Arc::clone(&self.lsp_manager);
        let lsp_paths = paths.clone();
        self.tokio_rt.spawn(async move {
            lsp_mgr.notify_watched_files(&lsp_paths).await;
        });

        let norm_key = |p: &Path| -> String {
            let s = p.to_string_lossy().replace('\\', "/");
            #[cfg(windows)]
            {
                s.to_ascii_lowercase()
            }
            #[cfg(not(windows))]
            {
                s
            }
        };
        let changed_keys: HashSet<String> = paths.iter().map(|p| norm_key(p)).collect();
        let mut clean_reload_indices = Vec::new();
        let mut deleted_open_files = Vec::new();

        for (ix, tab) in self.tabs.iter_mut().enumerate() {
            let OpenTab::Editor {
                path: Some(tab_path),
                is_dirty,
                disk_mtime,
                externally_modified,
                ..
            } = tab
            else {
                continue;
            };
            if !changed_keys.contains(&norm_key(tab_path)) {
                continue;
            }
            let current_mtime = file_mtime(tab_path);
            if current_mtime.is_none() && disk_mtime.is_some() {
                *externally_modified = true;
                deleted_open_files.push(
                    tab_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                        .to_string(),
                );
            } else if current_mtime.is_some() && current_mtime != *disk_mtime {
                if *is_dirty {
                    *externally_modified = true;
                } else {
                    clean_reload_indices.push(ix);
                }
            }
        }

        for ix in clean_reload_indices {
            self.reload_tab_from_disk(ix, window, cx);
        }
        if !deleted_open_files.is_empty() {
            self.set_notice(
                format!(
                    "Open file deleted on disk: {} (save to recreate)",
                    deleted_open_files.join(", ")
                ),
                true,
                cx,
            );
        }

        // Always schedule a debounced refresh even if a Git refresh just finished (never drop updates!).
        let delay_ms = if self.git_refreshing_bg
            || self
                .last_git_refresh_finished
                .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
        {
            1600
        } else {
            800
        };

        self.watcher_refresh_seq = self.watcher_refresh_seq.wrapping_add(1);
        let seq = self.watcher_refresh_seq;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.watcher_refresh_seq == seq {
                    view.reindex_workspace_files(cx);
                    view.refresh_all_repos_silent(window, cx);
                }
            });
        })
        .detach();
    }

    pub fn reload_tab_from_disk(
        &mut self,
        tab_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Editor {
            path: Some(tab_path),
            state,
            is_dirty,
            disk_mtime,
            externally_modified,
            line_ending,
            ..
        }) = self.tabs.get_mut(tab_index)
        else {
            return;
        };

        let path_clone = tab_path.clone();
        match load_text_file(&path_clone) {
            Ok(loaded) => {
                *line_ending = loaded.line_ending;
                *is_dirty = false;
                *externally_modified = false;
                *disk_mtime = file_mtime(&path_clone);
                let text = loaded.content;
                state.update(cx, |ed, cx| {
                    let pos = ed.cursor_position();
                    ed.set_value(text, window, cx);
                    ed.set_cursor_position(pos, window, cx);
                });
                // Clear dirty flag & bump change seq so debounced auto-save skips this external reload.
                if let Some(OpenTab::Editor {
                    is_dirty,
                    lsp_change_seq,
                    ..
                }) = self.tabs.get_mut(tab_index)
                {
                    *is_dirty = false;
                    *lsp_change_seq = lsp_change_seq.wrapping_add(1);
                }
                self.refresh_editor_git_gutter(tab_index, window, cx);
                cx.notify();
            }
            Err(err) => {
                self.set_notice(format!("Reload failed: {err}"), true, cx);
            }
        }
    }

    // =========================================================================
    // LSP Lifecycle, Diagnostics, Formatting, Rename & References
    // =========================================================================

    pub fn start_lsp_background_loops(
        &mut self,
        mut diag_rx: mpsc::UnboundedReceiver<DiagnosticsUpdate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mgr = Arc::clone(&self.lsp_manager);
        let (srv_tx, mut srv_rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            let found = mgr.installed_servers().await;
            let _ = srv_tx.unbounded_send(found);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(found) = srv_rx.next().await {
                let _ = this.update(cx, |view, cx| {
                    view.installed_lsp_servers = found;
                    cx.notify();
                });
            }
        })
        .detach();

        cx.spawn_in(window, async move |this, cx| {
            while let Some(update) = diag_rx.next().await {
                let ok = this
                    .update(cx, |view, cx| {
                        view.apply_diagnostics_update(update, cx);
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_diagnostics_update(&mut self, update: DiagnosticsUpdate, cx: &mut Context<Self>) {
        let path = update.path;
        if update.diagnostics.is_empty() {
            self.diagnostics_by_file.remove(&path);
        } else {
            self.diagnostics_by_file
                .insert(path.clone(), update.diagnostics.clone());
        }
        if let Ok(mut cache) = self.diagnostics_cache.write() {
            if update.diagnostics.is_empty() {
                cache.remove(&path);
            } else {
                cache.insert(path.clone(), update.diagnostics.clone());
            }
        }

        for tab in &self.tabs {
            if let OpenTab::Editor {
                path: Some(tab_path),
                state,
                diag_ruler,
                ..
            } = tab
                && tab_path == &path
            {
                let ruler_items = state.update(cx, |ed, cx| {
                    apply_diagnostics_to_editor(ed, &update.diagnostics);
                    let items = build_diag_overview_decorations(ed.text(), &update.diagnostics);
                    cx.notify();
                    items
                });
                diag_ruler.set(ruler_items, cx);
            }
        }
        cx.notify();
    }

    pub fn notify_lsp_did_open(
        &self,
        path: &Path,
        language: &'static str,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.lsp_enabled || language == "text" {
            return;
        }
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let ws_root = resolve_workspace_root_for_file(path, &roots);
        let mgr = Arc::clone(&self.lsp_manager);
        let path_owned = path.to_path_buf();
        let (tx, mut rx) = mpsc::unbounded();

        self.tokio_rt.spawn(async move {
            if let Ok(Some(client)) = mgr.client_for_file(&ws_root, language).await {
                let _ = client.did_open(&path_owned, language, &text);
                let active = mgr.active_server_names().await;
                let _ = tx.unbounded_send(active);
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(active) = rx.next().await {
                let _ = this.update(cx, |view, cx| {
                    view.active_lsp_servers = active;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn schedule_lsp_did_change(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.lsp_enabled {
            return;
        }
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id() == tab_id) else {
            return;
        };
        let OpenTab::Editor {
            path: Some(path),
            language,
            state,
            lsp_change_seq,
            ..
        } = tab
        else {
            return;
        };
        *lsp_change_seq = lsp_change_seq.wrapping_add(1);
        let seq = *lsp_change_seq;
        let lang = *language;
        let path_owned = path.clone();
        let state_ent = state.clone();

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(220))
                .await;
            let _ = this.update(cx, |view, cx| {
                let still_latest = view.tabs.iter().any(|t| match t {
                    OpenTab::Editor {
                        id,
                        lsp_change_seq,
                        ..
                    } => *id == tab_id && *lsp_change_seq == seq,
                    _ => false,
                });
                if !still_latest {
                    return;
                }
                let text = state_ent.read(cx).value().to_string();
                let roots = view
                    .workspace
                    .as_ref()
                    .map(|w| w.roots.clone())
                    .unwrap_or_default();
                let ws_root = resolve_workspace_root_for_file(&path_owned, &roots);
                let mgr = Arc::clone(&view.lsp_manager);
                view.tokio_rt.spawn(async move {
                    if let Some(client) = mgr.existing_client(&ws_root, lang).await {
                        let _ = client.did_change(&path_owned, &text);
                    }
                });
            });
        })
        .detach();
    }

    pub fn schedule_debounced_auto_save(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Editor {
            path: Some(_),
            lsp_change_seq,
            ..
        }) = self.tabs.iter().find(|t| t.id() == tab_id)
        else {
            return;
        };
        let target_seq = *lsp_change_seq;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if !view.settings.auto_save {
                    return;
                }
                let should_save = view.tabs.iter().any(|t| {
                    t.id() == tab_id
                        && matches!(
                            t,
                            OpenTab::Editor {
                                is_dirty: true,
                                lsp_change_seq,
                                path: Some(_),
                                ..
                            } if *lsp_change_seq == target_seq
                        )
                });
                if should_save {
                    view.write_tab_to_disk_by_id(tab_id, window, cx);
                }
            });
        })
        .detach();
    }

    pub fn format_and_save_tab_by_id(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Editor {
            path: Some(file_path),
            language: lang,
            state,
            ..
        }) = self.tabs.iter().find(|t| t.id() == tab_id)
        else {
            self.write_tab_to_disk_by_id(tab_id, window, cx);
            return;
        };
        let file_path = file_path.clone();
        let lang = *lang;
        let state = state.clone();
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let ws_root = resolve_workspace_root_for_file(&file_path, &roots);
        let mgr = Arc::clone(&self.lsp_manager);
        let tab_sz = self.settings.tab_size as u32;
        let insert_spaces = !self.settings.hard_tabs;
        let text = state.read(cx).value().to_string();
        let (tx, mut rx) = mpsc::unbounded();

        self.tokio_rt.spawn(async move {
            let res = tokio::time::timeout(Duration::from_secs(2), async {
                let Some(client) = mgr.existing_client(&ws_root, lang).await else {
                    return Ok(Vec::new());
                };
                let _ = client.did_change(&file_path, &text);
                client.format_document(&file_path, tab_sz, insert_spaces).await
            })
            .await
            .unwrap_or_else(|_| Ok(Vec::new()));
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |view, window, cx| {
                    if let Ok(edits) = res
                        && !edits.is_empty()
                    {
                        state.update(cx, |ed, cx| {
                            crate::lsp_bridge::apply_lsp_edits_safely(ed, &edits, window, cx);
                        });
                    }
                    view.write_tab_to_disk_by_id(tab_id, window, cx);
                });
            }
        })
        .detach();
    }

    pub fn format_active_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, lang, state)) = self.focused_editor_context() else {
            return;
        };
        let Some(file_path) = path else {
            self.set_notice("Save file before formatting.", true, cx);
            return;
        };
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let ws_root = resolve_workspace_root_for_file(&file_path, &roots);
        let mgr = Arc::clone(&self.lsp_manager);
        let tab_sz = self.settings.tab_size as u32;
        let insert_spaces = !self.settings.hard_tabs;
        let text = state.read(cx).value().to_string();
        let (tx, mut rx) = mpsc::unbounded();

        self.tokio_rt.spawn(async move {
            let res = async {
                let Some(client) = mgr.client_for_file(&ws_root, lang).await? else {
                    return Ok(Vec::new());
                };
                let _ = client.did_change(&file_path, &text);
                client.format_document(&file_path, tab_sz, insert_spaces).await
            }
            .await;
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |view, window, cx| match res {
                    Ok(edits) if !edits.is_empty() => {
                        state.update(cx, |ed, cx| {
                            crate::lsp_bridge::apply_lsp_edits_safely(ed, &edits, window, cx);
                        });
                        view.set_notice("Formatted document.", false, cx);
                    }
                    Ok(_) => {
                        view.set_notice("No formatting changes (or no formatter).", false, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Format failed: {err}"), true, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn open_rename_symbol_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, state)) = self.focused_editor_context() else {
            return;
        };
        let current_word = {
            let ed = state.read(cx);
            let pos = ed.cursor_position();
            let rope = ed.text();
            let offset = rope.position_to_offset(&pos);
            rope.word_range(offset)
                .map(|r| rope.slice(r).to_string())
                .unwrap_or_default()
        };
        self.overlay = OverlayMode::RenameSymbol;
        self.rename_input.update(cx, |inp, cx| {
            inp.set_value(current_word, window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub fn submit_rename_symbol(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new_name = self.rename_input.read(cx).value().trim().to_string();
        if new_name.is_empty() {
            return;
        }
        self.overlay = OverlayMode::None;

        let Some((Some(file_path), lang, state)) = self.focused_editor_context() else {
            cx.notify();
            return;
        };
        let pos = state.read(cx).cursor_position();
        let text = state.read(cx).value().to_string();
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let ws_root = resolve_workspace_root_for_file(&file_path, &roots);
        let mgr = Arc::clone(&self.lsp_manager);
        let (tx, mut rx) = mpsc::unbounded();

        self.tokio_rt.spawn(async move {
            let res = async {
                let Some(client) = mgr.client_for_file(&ws_root, lang).await? else {
                    return Ok(None);
                };
                let _ = client.did_change(&file_path, &text);
                client.rename(&file_path, pos, new_name).await
            }
            .await;
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |view, window, cx| match res {
                    Ok(Some(edit)) => {
                        view.apply_workspace_edit(edit, window, cx);
                    }
                    Ok(None) => {
                        view.set_notice("No rename edits returned by LSP.", true, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Rename failed: {err}"), true, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn apply_workspace_edit(
        &mut self,
        edit: lsp_types::WorkspaceEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut merged_changes: std::collections::HashMap<lsp_types::Uri, Vec<lsp_types::TextEdit>> =
            std::collections::HashMap::new();
        if let Some(changes) = edit.changes {
            for (uri, edits) in changes {
                merged_changes.entry(uri).or_default().extend(edits);
            }
        }
        if let Some(doc_changes) = edit.document_changes {
            match doc_changes {
                lsp_types::DocumentChanges::Edits(list) => {
                    for tde in list {
                        for e in tde.edits {
                            let te = match e {
                                lsp_types::OneOf::Left(te) => te,
                                lsp_types::OneOf::Right(ate) => ate.text_edit,
                            };
                            merged_changes
                                .entry(tde.text_document.uri.clone())
                                .or_default()
                                .push(te);
                        }
                    }
                }
                lsp_types::DocumentChanges::Operations(ops) => {
                    for op in ops {
                        if let lsp_types::DocumentChangeOperation::Edit(tde) = op {
                            for e in tde.edits {
                                let te = match e {
                                    lsp_types::OneOf::Left(te) => te,
                                    lsp_types::OneOf::Right(ate) => ate.text_edit,
                                };
                                merged_changes
                                    .entry(tde.text_document.uri.clone())
                                    .or_default()
                                    .push(te);
                            }
                        }
                    }
                }
            }
        }
        if merged_changes.is_empty() {
            self.set_notice("WorkspaceEdit had no file changes.", false, cx);
            return;
        }
        let mut files_touched = 0usize;
        for (uri, text_edits) in merged_changes {
            let Some(target_path) = uri_to_path(&uri) else {
                continue;
            };
            if let Some(ix) = self.tabs.iter().position(|t| t.path() == Some(&target_path)) {
                if let OpenTab::Editor { state, .. } = &self.tabs[ix] {
                    state.update(cx, |ed, cx| {
                        crate::lsp_bridge::apply_lsp_edits_safely(ed, &text_edits, window, cx);
                    });
                    files_touched += 1;
                }
            } else if let Ok(loaded) = load_text_file(&target_path) {
                let rope = gpui_kit::component::input::Rope::from(loaded.content.as_str());
                let mut content = loaded.content;
                for te in crate::lsp_bridge::sort_lsp_edits_descending(&text_edits) {
                    let start = rope.position_to_offset(&te.range.start).min(content.len());
                    let end = rope.position_to_offset(&te.range.end).min(content.len()).max(start);
                    content.replace_range(start..end, &te.new_text);
                }
                let _ = tylos_editor::save_text_file(
                    &target_path,
                    &content,
                    loaded.line_ending,
                );
                files_touched += 1;
            }
        }
        self.set_notice(
            format!("Renamed symbol across {files_touched} file(s)."),
            false,
            cx,
        );
    }

    pub fn find_references_at_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((Some(file_path), lang, state)) = self.focused_editor_context() else {
            return;
        };
        let pos = state.read(cx).cursor_position();
        let text = state.read(cx).value().to_string();
        let roots = self
            .workspace
            .as_ref()
            .map(|w| w.roots.clone())
            .unwrap_or_default();
        let ws_root = resolve_workspace_root_for_file(&file_path, &roots);
        let mgr = Arc::clone(&self.lsp_manager);
        let (tx, mut rx) = mpsc::unbounded();

        self.tokio_rt.spawn(async move {
            let res = async {
                let Some(client) = mgr.client_for_file(&ws_root, lang).await? else {
                    return Ok(Vec::new());
                };
                let _ = client.did_change(&file_path, &text);
                client.references(&file_path, pos).await
            }
            .await;
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |view, window, cx| match res {
                    Ok(locs) => {
                        let mut hits = Vec::new();
                        for loc in locs {
                            if let Some(path) = uri_to_path(&loc.uri) {
                                let line = loc.range.start.line + 1;
                                let col = loc.range.start.character + 1;
                                let preview = std::fs::read_to_string(&path)
                                    .ok()
                                    .and_then(|s| {
                                        s.lines()
                                            .nth(loc.range.start.line as usize)
                                            .map(|l| l.trim().to_string())
                                    })
                                    .unwrap_or_default();
                                hits.push(ReferenceHit {
                                    path,
                                    line,
                                    col,
                                    preview,
                                });
                            }
                        }
                        view.references_results = hits;
                        view.open_bottom_tab(BottomTab::Problems, window, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Find references failed: {err}"), true, cx);
                    }
                });
            }
        })
        .detach();
    }

    // =========================================================================
    // Git Gutter, Blame, Stash & Conflict Resolution
    // =========================================================================

    pub fn refresh_editor_git_gutter(
        &mut self,
        tab_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(OpenTab::Editor {
            id: tab_id,
            path: Some(file_path),
            ..
        }) = self.tabs.get(tab_index)
        else {
            return;
        };
        let tab_id = *tab_id;
        let file_path = file_path.clone();

        let Some((repo_root, rel_path)) = self.find_repo_for_file(&file_path) else {
            return;
        };

        cx.spawn_in(window, async move |this, cx| {
            let changes = cx
                .background_executor()
                .spawn(async move { get_file_gutter_changes(&repo_root, &rel_path) })
                .await;
            if let Ok(ranges) = changes {
                let _ = this.update(cx, |view, cx| {
                    if let Some(OpenTab::Editor {
                        state, git_gutter, ..
                    }) = view.tabs.iter().find(|t| t.id() == tab_id)
                    {
                        let decs = build_git_gutter_decorations(state.read(cx).text(), &ranges);
                        git_gutter.set(decs, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn refresh_all_editor_gutters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for ix in 0..self.tabs.len() {
            if matches!(self.tabs[ix], OpenTab::Editor { path: Some(_), .. }) {
                self.refresh_editor_git_gutter(ix, window, cx);
            }
        }
    }

    pub fn refresh_current_line_blame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((Some(file_path), _, state)) = self.focused_editor_context() else {
            self.current_blame = None;
            return;
        };
        let Some((repo_root, rel_path)) = self.find_repo_for_file(&file_path) else {
            self.current_blame = None;
            return;
        };
        let line_1based = state.read(cx).cursor_position().line as usize + 1;

        cx.spawn_in(window, async move |this, cx| {
            let blame = cx
                .background_executor()
                .spawn(async move { blame_line(&repo_root, &rel_path, line_1based) })
                .await
                .ok()
                .flatten();
            let _ = this.update(cx, |view, cx| {
                view.current_blame = blame;
                cx.notify();
            });
        })
        .detach();
    }

    fn find_repo_for_file(&self, file_path: &Path) -> Option<(PathBuf, String)> {
        let mut best: Option<&PathBuf> = None;
        for rr in &self.repo_roots {
            if file_path.starts_with(rr)
                && best.is_none_or(|b| rr.as_os_str().len() > b.as_os_str().len())
            {
                best = Some(rr);
            }
        }
        let repo_root = best?.clone();
        let rel = file_path
            .strip_prefix(&repo_root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        Some((repo_root, rel))
    }

    pub fn stash_push_repo(
        &mut self,
        repo_root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let msg = self.stash_message_input.read(cx).value().to_string();
        self.git_busy = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { stash_push(&repo_root, &msg, true) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok(()) => {
                        view.stash_message_input
                            .update(cx, |inp, cx| inp.set_value("", window, cx));
                        view.set_notice("Stashed changes.", false, cx);
                        view.refresh_all_repos(window, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Stash failed: {err}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn stash_action_repo(
        &mut self,
        repo_root: PathBuf,
        action: &'static str,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.git_busy = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    match action {
                        "pop" => stash_pop(&repo_root, index),
                        "apply" => stash_apply(&repo_root, index),
                        _ => stash_drop(&repo_root, index),
                    }
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok(()) => {
                        view.set_notice(format!("Stash {action} completed."), false, cx);
                        view.refresh_all_repos(window, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Stash {action} failed: {err}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn resolve_repo_conflict(
        &mut self,
        repo_root: PathBuf,
        rel_path: String,
        use_ours: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.git_busy = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { resolve_conflict(&repo_root, &rel_path, use_ours) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.git_busy = false;
                match res {
                    Ok(()) => {
                        view.set_notice(
                            if use_ours {
                                "Resolved conflict using Ours."
                            } else {
                                "Resolved conflict using Theirs."
                            },
                            false,
                            cx,
                        );
                        view.refresh_all_repos(window, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Conflict resolve failed: {err}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    // =========================================================================
    // Task & Test Runner (Output & Terminal)
    // =========================================================================

    pub fn run_task_in_output(
        &mut self,
        task: tylos_debug::TaskSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_active_task(cx);
        self.task_running = true;
        self.active_task_name = Some(task.name.clone());
        self.task_output_lines.clear();
        self.task_output_lines
            .push(format!("$ {}  (in {})", task.display_command(), task.cwd.display()));

        let (tx, mut rx) = mpsc::unbounded::<Option<String>>();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        self.task_stop_tx = Some(stop_tx);

        std::thread::Builder::new()
            .name("tylos-task-runner".to_string())
            .spawn(move || {
                let (spawn_prog, spawn_args) =
                    match tylos_terminal::resolve_command_for_spawn(&task.command, &task.args) {
                        Some(resolved) => (resolved.program, resolved.args),
                        None => (task.command.clone(), task.args.clone()),
                    };
                let mut cmd = Command::new(&spawn_prog);
                cmd.args(&spawn_args)
                    .current_dir(&task.cwd)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                #[cfg(windows)]
                cmd.creation_flags(CREATE_NO_WINDOW);

                let Ok(mut child) = cmd.spawn() else {
                    let _ = tx.unbounded_send(Some(format!(
                        "Failed to start command '{}'",
                        task.command
                    )));
                    let _ = tx.unbounded_send(None);
                    return;
                };
                let process_job = tylos_terminal::ProcessTreeGuard::for_pid(child.id());

                if let Some(stdout) = child.stdout.take() {
                    let tx_out = tx.clone();
                    std::thread::spawn(move || {
                        let reader = BufReader::new(stdout);
                        for line in reader.lines().map_while(Result::ok) {
                            let _ = tx_out.unbounded_send(Some(line));
                        }
                    });
                }
                if let Some(stderr) = child.stderr.take() {
                    let tx_err = tx.clone();
                    std::thread::spawn(move || {
                        let reader = BufReader::new(stderr);
                        for line in reader.lines().map_while(Result::ok) {
                            let _ = tx_err.unbounded_send(Some(line));
                        }
                    });
                }

                loop {
                    if stop_rx.try_recv().is_ok() {
                        if let Some(ref job) = process_job {
                            job.terminate();
                        }
                        let _ = child.kill();
                        let _ = tx.unbounded_send(Some("[Task stopped by user]".to_string()));
                        break;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            let _ = tx.unbounded_send(Some(format!(
                                "[Process exited with code {}]",
                                status.code().unwrap_or(-1)
                            )));
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(60)),
                        Err(_) => break,
                    }
                }
                drop(process_job);
                let _ = tx.unbounded_send(None);
            })
            .ok();

        cx.spawn_in(window, async move |this, cx| {
            while let Some(item) = rx.next().await {
                let done = item.is_none();
                let _ = this.update(cx, |view, cx| {
                    if let Some(line) = item {
                        if view.task_output_lines.len() >= 1500 {
                            view.task_output_lines.drain(..300);
                        }
                        view.task_output_lines.push(line);
                    } else {
                        view.task_running = false;
                        view.task_stop_tx = None;
                    }
                    cx.notify();
                });
                if done {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub fn stop_active_task(&mut self, cx: &mut Context<Self>) {
        if let Some(tx) = self.task_stop_tx.take() {
            let _ = tx.send(());
        }
        self.task_running = false;
        cx.notify();
    }

    pub fn run_task_in_terminal(
        &mut self,
        task: tylos_debug::TaskSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cmd_str = format!("{}\r", task.display_command());
        self.spawn_terminal_tab(Some(task.cwd), window, cx);
        if let Some((_, tab)) = self.active_terminal_session() {
            tab.session.write_bytes(cmd_str.as_bytes());
        }
    }

    // =========================================================================
    // DAP Debugger & Breakpoints
    // =========================================================================

    pub fn toggle_breakpoint_at_cursor(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some((Some(file_path), _, state)) = self.focused_editor_context() else {
            return;
        };
        let line_1 = state.read(cx).cursor_position().line + 1;
        let entry = self.breakpoints.entry(file_path.clone()).or_default();
        if let Some(pos) = entry.iter().position(|&l| l == line_1) {
            entry.remove(pos);
        } else {
            entry.push(line_1);
            entry.sort_unstable();
        }
        let lines_for_dap = entry.clone();
        self.sync_editor_line_markers(cx);

        if let Some(client) = self.dap_client.clone() {
            let p = file_path.clone();
            self.tokio_rt.spawn(async move {
                let _ = client.set_breakpoints(&p, &lines_for_dap).await;
            });
        }
        cx.notify();
    }

    pub fn remove_breakpoint(&mut self, path: &Path, line: u32, cx: &mut Context<Self>) {
        if let Some(list) = self.breakpoints.get_mut(path) {
            list.retain(|&l| l != line);
            let lines_for_dap = list.clone();
            if list.is_empty() {
                self.breakpoints.remove(path);
            }
            if let Some(client) = self.dap_client.clone() {
                let p = path.to_path_buf();
                self.tokio_rt.spawn(async move {
                    let _ = client.set_breakpoints(&p, &lines_for_dap).await;
                });
            }
        }
        self.sync_editor_line_markers(cx);
        cx.notify();
    }

    pub fn sync_editor_line_markers(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let OpenTab::Editor {
                path: Some(p),
                line_markers,
                state,
                ..
            } = tab
            {
                if let Ok(mut guard) = line_markers.write() {
                    guard.breakpoints = self
                        .breakpoints
                        .get(p)
                        .map(|v| v.iter().copied().collect())
                        .unwrap_or_default();
                    guard.active_debug_line = self
                        .active_debug_location
                        .as_ref()
                        .filter(|(dp, _)| dp == p)
                        .map(|(_, l)| *l);
                }
                state.update(cx, |_, cx| cx.notify());
            }
        }
    }

    pub fn apply_launch_config_preset(
        &mut self,
        idx: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_launch_config = idx;
        if let Some(cfg) = idx.and_then(|i| self.launch_configs.get(i)).cloned() {
            let adapters = builtin_dap_adapters();
            if let Some(pos) = adapters.iter().position(|a| a.id == cfg.adapter) {
                self.selected_dap_adapter = pos;
            }
            let prog = if cfg.request == "attach" && cfg.program.is_empty() {
                cfg.port
                    .map(|p| format!("attach:{p}"))
                    .or_else(|| cfg.pid.map(|pid| format!("pid:{pid}")))
                    .unwrap_or_else(|| "attach".to_string())
            } else {
                cfg.program.clone()
            };
            let args_joined = cfg.args.join(" ");
            self.debug_program_input
                .update(cx, |inp, cx| inp.set_value(prog, window, cx));
            self.debug_args_input
                .update(cx, |inp, cx| inp.set_value(args_joined, window, cx));
        }
        cx.notify();
    }

    pub fn debug_start_or_continue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dap_running {
            if let (Some(client), Some(tid)) = (self.dap_client.clone(), self.dap_paused_thread) {
                self.dap_paused_thread = None;
                self.dap_selected_frame_id = None;
                self.dap_frames.clear();
                self.dap_variables.clear();
                self.dap_expanded_vars.clear();
                self.dap_loading_vrefs.clear();
                self.active_debug_location = None;
                self.sync_editor_line_markers(cx);
                self.tokio_rt.spawn(async move {
                    let _ = client.continue_exec(tid).await;
                });
                cx.notify();
            }
            return;
        }

        let active_launch = self
            .selected_launch_config
            .and_then(|ix| self.launch_configs.get(ix))
            .cloned();
        let is_attach = active_launch
            .as_ref()
            .is_some_and(|c| c.request == "attach");
        let program = self.debug_program_input.read(cx).value().trim().to_string();
        if !is_attach && program.is_empty() {
            self.active_panel = crate::state::SidebarPanel::Debug;
            self.sidebar_visible = true;
            self.set_notice(
                "Enter target executable / script path in Run & Debug panel.",
                true,
                cx,
            );
            return;
        }

        let adapters = builtin_dap_adapters();
        let Some(adapter) = adapters
            .get(self.selected_dap_adapter.min(adapters.len().saturating_sub(1)))
            .cloned()
        else {
            return;
        };
        let args_str = self.debug_args_input.read(cx).value().to_string();
        let args: Vec<String> = args_str.split_whitespace().map(ToString::to_string).collect();
        let cwd = active_launch
            .as_ref()
            .map(|c| c.cwd.clone())
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.preferred_terminal_cwd());
        let attach_port = active_launch.as_ref().and_then(|c| c.port);
        let attach_pid = active_launch.as_ref().and_then(|c| c.pid);
        let stop_on_entry = active_launch.as_ref().is_some_and(|c| c.stop_on_entry);
        let bps = self.breakpoints.clone();

        self.debug_console_lines.clear();
        self.debug_console_lines.push(if is_attach {
            format!("[DAP] Attaching {}...", adapter.label)
        } else {
            format!("[DAP] Starting {} on '{}'...", adapter.label, program)
        });
        self.open_bottom_tab(BottomTab::DebugConsole, window, cx);
        self.dap_running = true;

        let (tx, mut rx) = mpsc::unbounded();
        let (ev_fwd_tx, mut ev_fwd_rx) = mpsc::unbounded::<DapEvent>();

        self.tokio_rt.spawn(async move {
            let res = async {
                let (client, mut ev_rx) =
                    DapClient::start(&adapter.command, &adapter.args, &cwd).await?;
                let _ = client.initialize(&adapter.adapter_id).await?;
                // Spawn launch/attach concurrently or await `Initialized` per DAP spec:
                // some adapters emit `initialized` right after `initialize`, others during `launch`.
                let ev_tx_init = ev_fwd_tx.clone();
                let init_seen = tokio::time::timeout(Duration::from_millis(1200), async {
                    while let Some(ev) = ev_rx.next().await {
                        let is_init = matches!(ev, DapEvent::Initialized);
                        let _ = ev_tx_init.unbounded_send(ev);
                        if is_init {
                            return true;
                        }
                    }
                    false
                })
                .await
                .unwrap_or(false);

                let start_fut = async {
                    if is_attach {
                        client.attach(attach_port, attach_pid, &cwd).await
                    } else {
                        client.launch(&program, &args, &cwd, stop_on_entry).await
                    }
                };
                if !init_seen {
                    let ev_tx_launch = ev_fwd_tx.clone();
                    let wait_init = async {
                        while let Some(ev) = ev_rx.next().await {
                            let is_init = matches!(ev, DapEvent::Initialized);
                            let _ = ev_tx_launch.unbounded_send(ev);
                            if is_init {
                                break;
                            }
                        }
                    };
                    let (launch_res, _) = tokio::join!(
                        start_fut,
                        tokio::time::timeout(Duration::from_secs(3), wait_init)
                    );
                    launch_res?;
                } else {
                    start_fut.await?;
                }

                for (path, lines) in bps {
                    let _ = client.set_breakpoints(&path, &lines).await;
                }
                let _ = client.configuration_done().await;
                tokio::spawn(async move {
                    while let Some(ev) = ev_rx.next().await {
                        if ev_fwd_tx.unbounded_send(ev).is_err() {
                            break;
                        }
                    }
                });
                Ok::<Arc<DapClient>, anyhow::Error>(client)
            }
            .await;
            let _ = tx.unbounded_send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let ok = this
                    .update(cx, |view, cx| match res {
                        Ok(client) => {
                            view.dap_client = Some(client);
                            view.set_notice("Debug session started.", false, cx);
                        }
                        Err(err) => {
                            view.dap_running = false;
                            view.debug_console_lines
                                .push(format!("[DAP Error] {err}"));
                            view.set_notice(format!("Debug failed: {err}"), true, cx);
                        }
                    })
                    .is_ok();
                if !ok {
                    return;
                }
            }

            while let Some(ev) = ev_fwd_rx.next().await {
                let ok = this
                    .update_in(cx, |view, window, cx| {
                        view.handle_dap_event(ev, window, cx);
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();
    }

    fn handle_dap_event(&mut self, ev: DapEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            DapEvent::Initialized => {
                self.debug_console_lines
                    .push("[DAP] Adapter initialized.".to_string());
            }
            DapEvent::Output { category, text } => {
                for line in text.lines() {
                    self.debug_console_lines
                        .push(format!("[{category}] {line}"));
                }
            }
            DapEvent::Stopped {
                thread_id,
                reason,
                description,
            } => {
                self.dap_paused_thread = Some(thread_id);
                self.dap_last_thread_id = thread_id;
                self.dap_expanded_vars.clear();
                self.dap_loading_vrefs.clear();
                self.debug_console_lines.push(format!(
                    "[DAP] Stopped (thread {thread_id}, reason: {reason}{})",
                    description
                        .as_deref()
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default()
                ));
                if let Some(client) = self.dap_client.clone() {
                    let (tx, mut rx) = mpsc::unbounded();
                    self.tokio_rt.spawn(async move {
                        let frames = client.stack_trace(thread_id).await.unwrap_or_default();
                        let mut vars = Vec::new();
                        if let Some(top) = frames.first()
                            && let Ok(scopes) = client.scopes(top.id).await
                            && let Some(first_scope) = scopes.first()
                        {
                            vars = client
                                .variables(first_scope.variables_reference)
                                .await
                                .unwrap_or_default();
                        }
                        let _ = tx.unbounded_send((frames, vars));
                    });
                    cx.spawn_in(window, async move |this, cx| {
                        if let Some((frames, vars)) = rx.next().await {
                            let _ = this.update_in(cx, |view, window, cx| {
                                if let Some(top) = frames.first()
                                    && let Some(p) = &top.source_path
                                {
                                    view.active_debug_location = Some((p.clone(), top.line));
                                    view.open_file_in_tab_at(
                                        p.clone(),
                                        Some((top.line as usize, top.column as usize)),
                                        window,
                                        cx,
                                    );
                                }
                                view.dap_selected_frame_id = frames.first().map(|f| f.id);
                                view.dap_frames = frames;
                                view.dap_variables = vars;
                                view.sync_editor_line_markers(cx);
                                view.debug_refresh_watches(window, cx);
                            });
                        }
                    })
                    .detach();
                }
            }
            DapEvent::Continued { thread_id } => {
                self.dap_last_thread_id = thread_id;
                self.dap_paused_thread = None;
                self.dap_selected_frame_id = None;
                self.dap_expanded_vars.clear();
                self.dap_loading_vrefs.clear();
                self.active_debug_location = None;
                self.sync_editor_line_markers(cx);
            }
            DapEvent::Terminated | DapEvent::Exited { .. } => {
                self.dap_running = false;
                self.dap_paused_thread = None;
                self.dap_selected_frame_id = None;
                self.dap_client = None;
                self.dap_frames.clear();
                self.dap_variables.clear();
                self.dap_expanded_vars.clear();
                self.dap_loading_vrefs.clear();
                self.active_debug_location = None;
                self.sync_editor_line_markers(cx);
                self.debug_console_lines
                    .push("[DAP] Session ended.".to_string());
            }
        }
        cx.notify();
    }

    pub fn debug_select_frame(&mut self, frame_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.dap_selected_frame_id = Some(frame_id);
        self.dap_expanded_vars.clear();
        self.dap_loading_vrefs.clear();
        let Some(client) = self.dap_client.clone() else {
            cx.notify();
            return;
        };
        let (tx, mut rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            let mut vars = Vec::new();
            if let Ok(scopes) = client.scopes(frame_id).await
                && let Some(first_scope) = scopes.first()
            {
                vars = client
                    .variables(first_scope.variables_reference)
                    .await
                    .unwrap_or_default();
            }
            let _ = tx.unbounded_send(vars);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(vars) = rx.next().await {
                let _ = this.update_in(cx, |view, window, cx| {
                    if view.dap_selected_frame_id == Some(frame_id) {
                        view.dap_variables = vars;
                        view.debug_refresh_watches(window, cx);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        cx.notify();
    }

    pub fn debug_toggle_variable_expand(
        &mut self,
        vref: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if vref <= 0 {
            return;
        }
        if self.dap_expanded_vars.remove(&vref).is_some() {
            cx.notify();
            return;
        }
        let Some(client) = self.dap_client.clone() else {
            return;
        };
        if !self.dap_loading_vrefs.insert(vref) {
            return;
        }
        let (tx, mut rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            let res = client.variables(vref).await.unwrap_or_default();
            let _ = tx.unbounded_send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(children) = rx.next().await {
                let _ = this.update(cx, |view, cx| {
                    view.dap_loading_vrefs.remove(&vref);
                    view.dap_expanded_vars.insert(vref, children);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    pub fn debug_add_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expr = self.debug_watch_input.read(cx).value().trim().to_string();
        if expr.is_empty() {
            return;
        }
        self.debug_watch_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        if !self.debug_watches.iter().any(|(e, _)| e == &expr) {
            self.debug_watches.push((expr, "<pending>".to_string()));
        }
        self.debug_refresh_watches(window, cx);
    }

    pub fn debug_remove_watch(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.debug_watches.len() {
            self.debug_watches.remove(ix);
            cx.notify();
        }
    }

    pub fn debug_refresh_watches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.debug_watches.is_empty() {
            return;
        }
        let Some(client) = self.dap_client.clone() else {
            for (_, res) in &mut self.debug_watches {
                *res = "<not running>".to_string();
            }
            cx.notify();
            return;
        };
        let frame_id = self
            .dap_selected_frame_id
            .or_else(|| self.dap_frames.first().map(|f| f.id));
        let exprs: Vec<String> = self.debug_watches.iter().map(|(e, _)| e.clone()).collect();
        let (tx, mut rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            let mut results = Vec::with_capacity(exprs.len());
            for expr in exprs {
                let val = match client.evaluate(&expr, frame_id).await {
                    Ok(v) if !v.is_empty() => v,
                    Ok(_) => "<empty>".to_string(),
                    Err(err) => format!("<err: {err}>"),
                };
                results.push((expr, val));
            }
            let _ = tx.unbounded_send(results);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(results) = rx.next().await {
                let _ = this.update(cx, |view, cx| {
                    for (expr, val) in results {
                        if let Some((_, slot)) =
                            view.debug_watches.iter_mut().find(|(e, _)| e == &expr)
                        {
                            *slot = val;
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn debug_pause(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(client) = self.dap_client.clone() {
            let tid = self.dap_paused_thread.unwrap_or(self.dap_last_thread_id);
            self.tokio_rt.spawn(async move {
                let _ = client.pause(tid).await;
            });
            cx.notify();
        }
    }

    pub fn debug_step(&mut self, kind: &'static str, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.dap_client.clone() else {
            return;
        };
        let Some(tid) = self.dap_paused_thread else {
            return;
        };
        self.tokio_rt.spawn(async move {
            match kind {
                "next" => {
                    let _ = client.next(tid).await;
                }
                "in" => {
                    let _ = client.step_in(tid).await;
                }
                _ => {
                    let _ = client.step_out(tid).await;
                }
            }
        });
        cx.notify();
    }

    pub fn debug_stop(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(client) = self.dap_client.take() {
            self.tokio_rt.spawn(async move {
                client.disconnect().await;
            });
        }
        self.dap_running = false;
        self.dap_paused_thread = None;
        self.dap_selected_frame_id = None;
        self.dap_frames.clear();
        self.dap_variables.clear();
        self.dap_expanded_vars.clear();
        self.dap_loading_vrefs.clear();
        self.active_debug_location = None;
        self.sync_editor_line_markers(cx);
        cx.notify();
    }

    pub fn evaluate_debug_console_expr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expr = self.debug_console_input.read(cx).value().trim().to_string();
        if expr.is_empty() {
            return;
        }
        self.debug_console_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.debug_console_lines.push(format!("> {expr}"));

        let Some(client) = self.dap_client.clone() else {
            self.debug_console_lines
                .push("No active debug session.".to_string());
            cx.notify();
            return;
        };
        let frame_id = self
            .dap_selected_frame_id
            .or_else(|| self.dap_frames.first().map(|f| f.id));
        let (tx, mut rx) = mpsc::unbounded();
        self.tokio_rt.spawn(async move {
            let res = client.evaluate(&expr, frame_id).await;
            let _ = tx.unbounded_send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update(cx, |view, cx| {
                    match res {
                        Ok(val) => view.debug_console_lines.push(val),
                        Err(err) => view.debug_console_lines.push(format!("Error: {err}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
}
