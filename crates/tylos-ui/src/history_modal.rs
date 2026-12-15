//! Split-pane Universal External Chat History & Cross-Agent Project Context Modal
//! (`OverlayMode::ExternalHistory`) discovering local history from Antigravity,
//! Codex / ChatGPT, Cursor, Claude Code, OpenCode, Gemini CLI, plus ChatGPT/Claude
//! Web export files (`conversations.json`, `.jsonl`, `.md`).
//!
//! Supports project-level browsing & filtering across all agents, multi-select batch
//! import (deduplicated), persistent per-project context injection for all future chats,
//! composer context chips, and seamless single-click "Continue in Tylos".

use crate::agent_chat::format_relative_time_short;
use crate::state::{OverlayMode, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    PathPromptOptions, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tylos_agent::{
    ExternalChatSessionSummary, ExternalChatTranscript, ExternalHistorySource, SessionSearchIndex,
    discover_all_external_sessions_with_options, group_sessions_by_project,
    load_external_transcript, parse_export_file_transcripts,
};
use tylos_workspace::{PersistedMessageRole, save_settings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkExternalAction {
    /// Import all selected conversations into Tylos project task history AND save to persistent Project Context.
    ImportTasksAndProjectContext,
    /// Save selected conversations into persistent Project Context only (auto-loaded into every new chat).
    SaveProjectContextOnly,
    /// Attach selected conversations as temporary chips on the current composer.
    AttachToComposer,
}

impl TylosAppView {
    pub fn open_external_history_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = OverlayMode::ExternalHistory;
        self.ext_history_search_input
            .update(cx, |inp, cx| inp.focus(window, cx));

        let stale = self
            .ext_history_last_scan
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(45));
        if stale || self.ext_history_sessions.is_empty() {
            self.refresh_external_history_sessions(cx);
        } else {
            self.ext_history_cache.dirty = true;
            if self.ext_history_selected_id.is_none() {
                self.select_first_visible_external_session(cx);
            }
        }
        cx.notify();
    }

    pub fn refresh_external_history_sessions(&mut self, cx: &mut Context<Self>) {
        if self.ext_history_loading {
            return;
        }
        self.ext_history_loading = true;
        cx.notify();

        let include_wsl = self.settings.wsl_history_enabled;
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let (discovered, fts_stats) = rt
                .spawn_blocking(move || {
                    let list = discover_all_external_sessions_with_options(include_wsl);
                    let stats = SessionSearchIndex::open_default()
                        .map(|idx| idx.stats())
                        .unwrap_or_default();
                    (list, stats)
                })
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                view.ext_history_loading = false;
                view.ext_history_last_scan = Some(Instant::now());
                view.ext_history_sessions = discovered;
                view.ext_history_fts_stats = fts_stats;

                // Default to "This Workspace" when at least 1 session matches active roots,
                // otherwise fall back smoothly to "All Projects" so the modal is immediately useful.
                let active_roots = view.active_workspace_root_paths();
                let has_ws_match = !active_roots.is_empty()
                    && view
                        .ext_history_sessions
                        .iter()
                        .any(|s| s.matches_workspace_roots(&active_roots));
                if view.ext_history_selected_id.is_none() && view.ext_history_project_filter.is_none()
                {
                    view.ext_history_workspace_only = has_ws_match;
                }
                view.ext_history_cache.dirty = true;
                view.select_first_visible_external_session(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs an instant SQLite FTS5 full-text search across indexed past chat transcripts.
    pub fn run_external_history_fts_search(&mut self, cx: &mut Context<Self>) {
        let query = self.ext_history_query.trim().to_string();
        if query.is_empty() {
            self.ext_history_fts_hits.clear();
            cx.notify();
            return;
        }
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let idx = SessionSearchIndex::open_default()?;
                    let stats = idx.stats();
                    let hits = idx.search(&query, None, 40)?;
                    Ok::<_, anyhow::Error>((hits, stats))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(Ok((hits, stats))) = res {
                    view.ext_history_fts_hits = hits;
                    view.ext_history_fts_stats = stats;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Incrementally indexes discovered sessions into `%APPDATA%\Tylos\session_search.db` (SQLite FTS5).
    pub fn index_external_history_fts(&mut self, cx: &mut Context<Self>) {
        if self.ext_history_fts_indexing {
            return;
        }
        let summaries = self.all_external_session_summaries();
        if summaries.is_empty() {
            self.set_notice("No discovered chats to index yet", false, cx);
            return;
        }
        self.ext_history_fts_indexing = true;
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    let mut idx = SessionSearchIndex::open_default()?;
                    let (indexed, _skipped) = idx.index_summaries_incremental(&summaries, 120)?;
                    let stats = idx.stats();
                    Ok::<_, anyhow::Error>((indexed, stats))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.ext_history_fts_indexing = false;
                match res {
                    Ok(Ok((newly, stats))) => {
                        view.ext_history_fts_stats = stats;
                        view.set_notice(
                            format!(
                                "FTS5 index ready: {} chats indexed ({newly} updated)",
                                stats.indexed_sessions
                            ),
                            false,
                            cx,
                        );
                        if view.ext_history_fts_mode && !view.ext_history_query.trim().is_empty() {
                            view.run_external_history_fts_search(cx);
                        }
                    }
                    Ok(Err(err)) => {
                        view.set_notice(format!("FTS5 indexing failed: {err}"), true, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("FTS5 indexing task failed: {err}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Toggles Windows WSL distro history scanning (`\\wsl.localhost\<distro>`).
    pub fn toggle_wsl_history_scan(&mut self, cx: &mut Context<Self>) {
        self.settings.wsl_history_enabled = !self.settings.wsl_history_enabled;
        self.sync_shared_settings();
        let s = self.settings.clone();
        self.tokio_rt.spawn_blocking(move || {
            let _ = save_settings(&s);
        });
        self.refresh_external_history_sessions(cx);
        cx.notify();
    }

    fn active_workspace_root_paths(&self) -> Vec<PathBuf> {
        self.workspace
            .as_ref()
            .map(|w| w.roots.iter().map(|r| r.path.clone()).collect())
            .unwrap_or_default()
    }

    fn all_external_session_summaries(&self) -> Vec<ExternalChatSessionSummary> {
        let mut combined = Vec::with_capacity(
            self.ext_history_imported_files.len() + self.ext_history_sessions.len(),
        );
        for t in &self.ext_history_imported_files {
            combined.push(t.summary.clone());
        }
        combined.extend(self.ext_history_sessions.iter().cloned());
        combined
    }

    /// Recomputes cached project groups, workspace matches, source counts, and filtered
    /// session list ONLY when inputs actually changed (ZERO work on hover/scroll frames).
    fn ensure_external_history_cache(&mut self) {
        let active_roots = self.active_workspace_root_paths();
        if !self.ext_history_cache.dirty && self.ext_history_cache.last_roots == active_roots {
            return;
        }
        let all = self.all_external_session_summaries();
        let total_count = all.len();
        let project_groups = group_sessions_by_project(&all, &active_roots);

        let mut matching_ws_ids: HashSet<String> = HashSet::new();
        for s in &all {
            if s.matches_workspace_roots(&active_roots) {
                matching_ws_ids.insert(s.id.clone());
            }
        }
        let ws_match_count = matching_ws_ids.len();

        let mut source_counts: HashMap<ExternalHistorySource, usize> = HashMap::new();
        for s in &all {
            if let Some(ref proj_key) = self.ext_history_project_filter {
                if !s.matches_project_key(proj_key) {
                    continue;
                }
            } else if self.ext_history_workspace_only
                && s.source != ExternalHistorySource::ChatGptExport
                && !matching_ws_ids.contains(&s.id)
            {
                continue;
            }
            *source_counts.entry(s.source).or_insert(0) += 1;
        }

        let q = self.ext_history_query.trim().to_ascii_lowercase();
        let mut filtered: Vec<ExternalChatSessionSummary> = all
            .into_iter()
            .filter(|s| {
                if let Some(src) = self.ext_history_source_filter
                    && s.source != src
                {
                    return false;
                }
                if let Some(ref proj_key) = self.ext_history_project_filter {
                    if !s.matches_project_key(proj_key) {
                        return false;
                    }
                } else if self.ext_history_workspace_only
                    && s.source != ExternalHistorySource::ChatGptExport
                    && !matching_ws_ids.contains(&s.id)
                {
                    return false;
                }
                if !q.is_empty() {
                    let hay = format!(
                        "{} {} {} {} {} {}",
                        s.title,
                        s.preview,
                        s.source.label(),
                        s.workspace_display_label().unwrap_or_default(),
                        s.git_branch.as_deref().unwrap_or(""),
                        s.model.as_deref().unwrap_or(""),
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(&q) {
                        return false;
                    }
                }
                true
            })
            .collect();

        filtered.sort_by(|a, b| {
            let am = matching_ws_ids.contains(&a.id);
            let bm = matching_ws_ids.contains(&b.id);
            bm.cmp(&am)
                .then_with(|| b.updated_at_unix.cmp(&a.updated_at_unix))
        });

        self.ext_history_cache = crate::state::ExternalHistoryCache {
            dirty: false,
            last_roots: active_roots,
            total_count,
            ws_match_count,
            project_groups,
            source_counts,
            filtered,
            matching_ws_ids,
        };
    }

    fn select_first_visible_external_session(&mut self, cx: &mut Context<Self>) {
        self.ensure_external_history_cache();
        if let Some(cur_id) = self.ext_history_selected_id.as_deref()
            && self
                .ext_history_cache
                .filtered
                .iter()
                .any(|s| s.id == cur_id)
        {
            return;
        }
        if let Some(first) = self.ext_history_cache.filtered.first().cloned() {
            self.select_external_session_for_preview(first, cx);
        } else {
            self.ext_history_selected_id = None;
            self.ext_history_preview = None;
            self.ext_history_preview_loading = false;
        }
    }

    pub fn select_external_session_for_preview(
        &mut self,
        summary: ExternalChatSessionSummary,
        cx: &mut Context<Self>,
    ) {
        let target_id = summary.id.clone();
        self.ext_history_selected_id = Some(target_id.clone());

        // Instant hit for file-imported transcripts already parsed in memory.
        if let Some(existing) = self
            .ext_history_imported_files
            .iter()
            .find(|t| t.summary.id == target_id)
            .cloned()
        {
            self.ext_history_preview = Some(existing);
            self.ext_history_preview_loading = false;
            cx.notify();
            return;
        }

        if self
            .ext_history_preview
            .as_ref()
            .is_some_and(|p| p.summary.id == target_id)
        {
            self.ext_history_preview_loading = false;
            cx.notify();
            return;
        }

        self.ext_history_preview = None;
        self.ext_history_preview_loading = true;
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || load_external_transcript(&summary))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.ext_history_selected_id.as_deref() != Some(target_id.as_str()) {
                    return;
                }
                view.ext_history_preview_loading = false;
                match res {
                    Ok(Ok(transcript)) => {
                        view.ext_history_preview = Some(transcript);
                    }
                    Ok(Err(err)) => {
                        view.set_notice(format!("Failed to load transcript: {err}"), true, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Transcript loader failed: {err}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn import_external_chat_export_file(&mut self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select ChatGPT / Claude conversations.json, .jsonl, or .md export".into()),
        });
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let res = rt
                .spawn_blocking(move || parse_export_file_transcripts(&path))
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(Ok(mut imported)) => {
                    let count = imported.len();
                    let first_summary = imported.first().map(|t| t.summary.clone());
                    // Merge into in-memory imported list (newest first).
                    imported.append(&mut view.ext_history_imported_files);
                    view.ext_history_imported_files = imported;
                    view.ext_history_workspace_only = false;
                    view.ext_history_project_filter = None;
                    view.ext_history_source_filter = Some(ExternalHistorySource::ChatGptExport);
                    view.ext_history_cache.dirty = true;
                    if let Some(first) = first_summary {
                        view.select_external_session_for_preview(first, cx);
                    }
                    view.set_notice(
                        format!("Loaded {count} conversation(s) from export file"),
                        false,
                        cx,
                    );
                    cx.notify();
                }
                Ok(Err(err)) => {
                    view.set_notice(format!("Import failed: {err}"), true, cx);
                }
                Err(err) => {
                    view.set_notice(format!("Import task failed: {err}"), true, cx);
                }
            });
        })
        .detach();
    }

    fn toggle_attach_preview_as_context(&mut self, cx: &mut Context<Self>) {
        let Some(transcript) = self.ext_history_preview.clone() else {
            return;
        };
        let include_artifacts = self.ext_history_include_artifacts;
        let cid = transcript.summary.id.clone();
        let already = self
            .agent_hub
            .read(cx)
            .has_attached_external_context(&cid, cx);
        if already {
            self.agent_hub.update(cx, |hub, cx| {
                hub.chat_view
                    .update(cx, |chat, cx| chat.remove_external_context(&cid, cx));
            });
            self.set_notice(
                format!("Removed context: {}", transcript.summary.title),
                false,
                cx,
            );
        } else {
            self.agent_hub.update(cx, |hub, cx| {
                hub.attach_external_transcript_as_context(&transcript, include_artifacts, cx);
            });
            if !self.dual_mode.agent_hub_active {
                self.dual_mode.ai_drawer_visible = true;
            }
        }
        cx.notify();
    }

    fn toggle_save_preview_to_project_context(&mut self, cx: &mut Context<Self>) {
        let Some(transcript) = self.ext_history_preview.clone() else {
            return;
        };
        let include_artifacts = self.ext_history_include_artifacts;
        let cid = transcript.summary.id.clone();
        let already_saved = self
            .agent_hub
            .read(cx)
            .selected_project_imported_context_entries()
            .iter()
            .any(|e| e.id == cid);
        if already_saved {
            self.agent_hub.update(cx, |hub, cx| {
                hub.remove_project_imported_context_item(&cid, cx);
            });
            self.set_notice(
                format!("Removed '{}' from persistent Project Context", transcript.summary.title),
                false,
                cx,
            );
        } else {
            self.agent_hub.update(cx, |hub, cx| {
                hub.save_transcripts_to_project_context(&[transcript], include_artifacts, cx);
            });
        }
        cx.notify();
    }

    fn continue_preview_in_tylos(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(transcript) = self.ext_history_preview.clone() else {
            return;
        };
        let include_artifacts = self.ext_history_include_artifacts;
        let ok = self.agent_hub.update(cx, |hub, cx| {
            hub.import_external_transcript_as_task(transcript, include_artifacts, window, cx)
        });
        if ok {
            self.overlay = OverlayMode::None;
            if !self.dual_mode.agent_hub_active {
                self.dual_mode.ai_drawer_visible = true;
                self.agent_hub
                    .update(cx, |hub, cx| hub.focus_composer(window, cx));
            }
            cx.notify();
        }
    }

    fn run_bulk_external_action(
        &mut self,
        summaries: Vec<ExternalChatSessionSummary>,
        action: BulkExternalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ext_history_bulk_importing || summaries.is_empty() {
            return;
        }
        self.ext_history_bulk_importing = true;
        cx.notify();

        let include_artifacts = self.ext_history_include_artifacts;
        let mem_cache: HashMap<String, ExternalChatTranscript> = self
            .ext_history_imported_files
            .iter()
            .map(|t| (t.summary.id.clone(), t.clone()))
            .collect();
        let rt = Arc::clone(&self.tokio_rt);

        cx.spawn_in(window, async move |this, cx| {
            let loaded_res = rt
                .spawn_blocking(move || {
                    let mut loaded: Vec<ExternalChatTranscript> = Vec::new();
                    for sum in summaries.into_iter().take(25) {
                        if let Some(cached) = mem_cache.get(&sum.id) {
                            loaded.push(cached.clone());
                        } else if let Ok(tr) = load_external_transcript(&sum) {
                            loaded.push(tr);
                        }
                    }
                    loaded
                })
                .await;

            let _ = this.update_in(cx, |view, window, cx| {
                view.ext_history_bulk_importing = false;
                let transcripts = loaded_res.unwrap_or_default();
                if transcripts.is_empty() {
                    view.set_notice(
                        "Could not load any transcript messages from the selected sessions.",
                        true,
                        cx,
                    );
                    cx.notify();
                    return;
                }
                match action {
                    BulkExternalAction::ImportTasksAndProjectContext => {
                        view.agent_hub.update(cx, |hub, cx| {
                            hub.import_multiple_external_transcripts(
                                transcripts,
                                include_artifacts,
                                true,
                                window,
                                cx,
                            );
                        });
                        view.ext_history_checked_ids.clear();
                        if !view.dual_mode.agent_hub_active {
                            view.dual_mode.ai_drawer_visible = true;
                        }
                    }
                    BulkExternalAction::SaveProjectContextOnly => {
                        view.agent_hub.update(cx, |hub, cx| {
                            hub.save_transcripts_to_project_context(
                                &transcripts,
                                include_artifacts,
                                cx,
                            );
                        });
                        view.ext_history_checked_ids.clear();
                    }
                    BulkExternalAction::AttachToComposer => {
                        let count = transcripts.len();
                        view.agent_hub.update(cx, |hub, cx| {
                            for tr in &transcripts {
                                hub.attach_external_transcript_as_context(
                                    tr,
                                    include_artifacts,
                                    cx,
                                );
                            }
                        });
                        view.ext_history_checked_ids.clear();
                        view.set_notice(
                            format!("Attached {count} conversation(s) as composer context"),
                            false,
                            cx,
                        );
                        if !view.dual_mode.agent_hub_active {
                            view.dual_mode.ai_drawer_visible = true;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn render_external_history_modal(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.ensure_external_history_cache();
        let has_active_roots = !self.ext_history_cache.last_roots.is_empty();
        let total_count = self.ext_history_cache.total_count;
        let ws_match_count = self.ext_history_cache.ws_match_count;
        let project_groups = &self.ext_history_cache.project_groups;
        let source_counts = &self.ext_history_cache.source_counts;
        let filtered = &self.ext_history_cache.filtered;
        let matching_ws_ids = &self.ext_history_cache.matching_ws_ids;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut source_tabs: Vec<ExternalHistorySource> =
            ExternalHistorySource::ALL_LOCAL.to_vec();
        if !self.ext_history_imported_files.is_empty() {
            source_tabs.push(ExternalHistorySource::ChatGptExport);
        }

        let hub_read = self.agent_hub.read(cx);
        let imported_ids = hub_read.imported_external_ids_for_selected_project();
        let saved_ctx_entries = hub_read.cached_project_context_entries();
        let saved_ctx_ids: HashSet<&str> =
            saved_ctx_entries.iter().map(|e| e.id.as_str()).collect();
        let attached_count = hub_read.chat_view.read(cx).attached_contexts.len();
        let active_profile_id = hub_read.chat_view.read(cx).selected_profile_id.clone();

        let selected_id = self.ext_history_selected_id.clone();
        let preview_opt = self.ext_history_preview.clone();
        let preview_is_attached = preview_opt
            .as_ref()
            .is_some_and(|p| hub_read.has_attached_external_context(&p.summary.id, cx));
        let preview_is_saved_ctx = preview_opt
            .as_ref()
            .is_some_and(|p| saved_ctx_ids.contains(p.summary.id.as_str()));
        let preview_is_imported = preview_opt
            .as_ref()
            .is_some_and(|p| imported_ids.contains(&p.summary.id));

        let include_artifacts = self.ext_history_include_artifacts;
        let ws_only = self.ext_history_workspace_only && self.ext_history_project_filter.is_none();
        let active_proj_filter = self.ext_history_project_filter.clone();
        let checked_count = self.ext_history_checked_ids.len();
        let bulk_busy = self.ext_history_bulk_importing;

        let visible_ids: Vec<String> = filtered.iter().take(25).map(|s| s.id.clone()).collect();
        let visible_for_project_import: Vec<ExternalChatSessionSummary> =
            filtered.iter().take(20).cloned().collect();
        let checked_summaries: Vec<ExternalChatSessionSummary> = if checked_count == 0 {
            Vec::new()
        } else {
            self.ext_history_imported_files
                .iter()
                .map(|t| &t.summary)
                .chain(self.ext_history_sessions.iter())
                .filter(|s| self.ext_history_checked_ids.contains(&s.id))
                .cloned()
                .collect()
        };
        let show_project_import_btn = (ws_only || active_proj_filter.is_some())
            && !visible_for_project_import.is_empty()
            && checked_count == 0;
        let active_project_label = active_proj_filter
            .as_deref()
            .and_then(|k| project_groups.iter().find(|g| g.key == k))
            .map(|g| g.label.clone())
            .unwrap_or_else(|| "Workspace".to_string());

        v_flex()
            .id("ext-history-modal")
            .w(crate::primitives::modal_viewport_size(window, 68.0, 46.0).0)
            .h(crate::primitives::modal_viewport_size(window, 68.0, 46.0).1)
            .rounded(px(10.))
            .bg(bg_canvas())
            .border_1()
            .border_color(border_strong())
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    this.overlay = OverlayMode::None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            // Header Bar
            .child(
                h_flex()
                    .h(gpui_kit::rems(2.75))
                    .px_3p5()
                    .bg(bg_rail())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .min_w_0()
                            .child(
                                Icon::new(LucideIcon::Clock)
                                    .size(icon_sm())
                                    .text_color(accent()),
                            )
                            .child(
                                div()
                                    .text_size(text_heading())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child("Project Chat History & Context"),
                            )
                            .when(attached_count > 0, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_elevated())
                                        .border_1()
                                        .border_color(border_strong())
                                        .text_size(text_badge())
                                        .text_color(accent())
                                        .flex_shrink_0()
                                        .child(format!("{attached_count} attached")),
                                )
                            })
                            .when(!saved_ctx_entries.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(accent_bg())
                                        .border_1()
                                        .border_color(border_strong())
                                        .text_size(text_badge())
                                        .text_color(accent())
                                        .flex_shrink_0()
                                        .child(format!("{} in project ctx", saved_ctx_entries.len())),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .flex_shrink_0()
                            // Workspace Scope Toggle
                            .when(has_active_roots, |el| {
                                el.child(
                                    h_flex()
                                        .p(px(2.))
                                        .gap_0p5()
                                        .rounded(px(6.))
                                        .bg(bg_canvas())
                                        .border_1()
                                        .border_color(border_subtle())
                                        .child(
                                            div()
                                                .id("ext-hist-scope-ws")
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .cursor_pointer()
                                                .text_size(text_meta())
                                                .bg(if ws_only {
                                                    bg_elevated()
                                                } else {
                                                    bg_canvas()
                                                })
                                                .text_color(if ws_only {
                                                    text_primary()
                                                } else {
                                                    text_muted()
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.ext_history_workspace_only = true;
                                                    this.ext_history_project_filter = None;
                                                    this.ext_history_cache.dirty = true;
                                                    this.select_first_visible_external_session(cx);
                                                    cx.notify();
                                                }))
                                                .child(SharedString::from(format!(
                                                    "This Workspace ({ws_match_count})"
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .id("ext-hist-scope-all")
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .cursor_pointer()
                                                .text_size(text_meta())
                                                .bg(if !ws_only && active_proj_filter.is_none() {
                                                    bg_elevated()
                                                } else {
                                                    bg_canvas()
                                                })
                                                .text_color(if !ws_only && active_proj_filter.is_none() {
                                                    text_primary()
                                                } else {
                                                    text_muted()
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.ext_history_workspace_only = false;
                                                    this.ext_history_project_filter = None;
                                                    this.ext_history_cache.dirty = true;
                                                    this.select_first_visible_external_session(cx);
                                                    cx.notify();
                                                }))
                                                .child(SharedString::from(format!(
                                                    "All Projects ({total_count})"
                                                ))),
                                        ),
                                )
                            })
                            .child(
                                Button::new("ext-hist-wsl-toggle")
                                    .small()
                                    .with_variant(if self.settings.wsl_history_enabled {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Ghost
                                    })
                                    .label(if self.settings.wsl_history_enabled {
                                        "WSL: ON"
                                    } else {
                                        "WSL: OFF"
                                    })
                                    .tooltip("Scan Claude/Codex/Gemini histories inside Windows WSL distros")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_wsl_history_scan(cx);
                                    })),
                            )
                            .child(
                                Button::new("ext-hist-import-file")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::FolderOpen)
                                    .label("Import File…")
                                    .tooltip("Import ChatGPT Web conversations.json, Claude export, .jsonl, or .md")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.import_external_chat_export_file(cx);
                                    })),
                            )
                            .child(
                                Button::new("ext-hist-refresh")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::RefreshCw)
                                    .tooltip("Rescan local AI histories")
                                    .disabled(self.ext_history_loading)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_external_history_sessions(cx);
                                    })),
                            )
                            .child(
                                Button::new("ext-hist-close")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::X)
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay = OverlayMode::None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Search, Source Filter & Project Filter Bar
            .child(
                v_flex()
                    .px_3p5()
                    .py_2()
                    .gap_2()
                    .bg(bg_surface())
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(Input::new(&self.ext_history_search_input).cleanable(true)))
                            .child(
                                Button::new("ext-hist-fts-mode")
                                    .small()
                                    .with_variant(if self.ext_history_fts_mode {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .icon(LucideIcon::Search)
                                    .label("Full-Text (FTS5)")
                                    .tooltip("Search inside full message & artifact bodies using SQLite FTS5")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.ext_history_fts_mode = !this.ext_history_fts_mode;
                                        if this.ext_history_fts_mode {
                                            if this.ext_history_fts_stats.indexed_sessions == 0 {
                                                this.index_external_history_fts(cx);
                                            }
                                            this.run_external_history_fts_search(cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("ext-hist-fts-index-btn")
                                    .secondary()
                                    .small()
                                    .loading(self.ext_history_fts_indexing)
                                    .label(SharedString::from(format!(
                                        "Index ({})",
                                        self.ext_history_fts_stats.indexed_sessions
                                    )))
                                    .tooltip("Incrementally build/update the local SQLite FTS5 full-text search index")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.index_external_history_fts(cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .items_center()
                            .child(
                                Button::new("ext-src-all")
                                    .small()
                                    .with_variant(if self.ext_history_source_filter.is_none() {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Ghost
                                    })
                                    .label(format!(
                                        "All ({})",
                                        source_counts.values().sum::<usize>()
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.ext_history_source_filter = None;
                                        this.ext_history_cache.dirty = true;
                                        this.select_first_visible_external_session(cx);
                                        cx.notify();
                                    })),
                            )
                            .children(source_tabs.into_iter().enumerate().filter_map(
                                |(six, src)| {
                                    let cnt = source_counts.get(&src).copied().unwrap_or(0);
                                    if cnt == 0
                                        && self.ext_history_source_filter != Some(src)
                                        && !matches!(
                                            src,
                                            ExternalHistorySource::Antigravity
                                                | ExternalHistorySource::Codex
                                                | ExternalHistorySource::Cursor
                                        )
                                    {
                                        return None;
                                    }
                                    let active = self.ext_history_source_filter == Some(src);
                                    Some(
                                        Button::new(("ext-src-tab", six))
                                            .small()
                                            .with_variant(if active {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .label(format!("{} ({cnt})", src.label()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.ext_history_source_filter = Some(src);
                                                this.ext_history_cache.dirty = true;
                                                this.select_first_visible_external_session(cx);
                                                cx.notify();
                                            })),
                                    )
                                },
                            )),
                    )
                    // Detected Projects Row across Antigravity / Cursor / Codex / Claude / OpenCode
                    .when(!project_groups.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .gap_1()
                                .flex_wrap()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(text_badge())
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(text_muted())
                                        .mr_1()
                                        .child("PROJECTS:"),
                                )
                                .children(project_groups.iter().take(10).enumerate().map(
                                    |(pix, grp)| {
                                        let is_active =
                                            active_proj_filter.as_deref() == Some(grp.key.as_str());
                                        let key_click = grp.key.clone();
                                        let label = format!("{} ({})", grp.label, grp.session_count);
                                        h_flex()
                                            .id(("ext-proj-chip", pix))
                                            .px_2()
                                            .py_0p5()
                                            .gap_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .bg(if is_active {
                                                accent_bg()
                                            } else {
                                                bg_canvas()
                                            })
                                            .border_1()
                                            .border_color(if is_active {
                                                accent()
                                            } else {
                                                border_subtle()
                                            })
                                            .hover(|s| s.bg(bg_elevated()))
                                            .items_center()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if this.ext_history_project_filter.as_deref()
                                                    == Some(key_click.as_str())
                                                {
                                                    this.ext_history_project_filter = None;
                                                } else {
                                                    this.ext_history_project_filter =
                                                        Some(key_click.clone());
                                                    this.ext_history_workspace_only = false;
                                                }
                                                this.ext_history_cache.dirty = true;
                                                this.select_first_visible_external_session(cx);
                                                cx.notify();
                                            }))
                                            .when(grp.matches_active_workspace, |d| {
                                                d.child(
                                                    div()
                                                        .w(px(6.))
                                                        .h(px(6.))
                                                        .rounded(px(99.))
                                                        .bg(success())
                                                        .flex_shrink_0(),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(if is_active {
                                                        text_primary()
                                                    } else {
                                                        text_secondary()
                                                    })
                                                    .child(SharedString::from(label)),
                                            )
                                    },
                                )),
                        )
                    })
                    // Active Persistent Project Context Banner
                    .when(!saved_ctx_entries.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .px_2p5()
                                .py_1p5()
                                .gap_2()
                                .rounded(px(6.))
                                .bg(accent_bg())
                                .border_1()
                                .border_color(border_strong())
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            Icon::new(LucideIcon::BookOpen)
                                                .size(icon_xs())
                                                .text_color(accent()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(format!(
                                                    "Persistent Project Context: {} imported chat{} auto-loaded into every new chat in this project",
                                                    saved_ctx_entries.len(),
                                                    if saved_ctx_entries.len() == 1 { "" } else { "s" }
                                                )),
                                        ),
                                )
                                .child(
                                    Button::new("ext-hist-clear-proj-ctx")
                                        .ghost()
                                        .small()
                                        .label("Clear")
                                        .tooltip("Clear saved persistent imported project context")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.agent_hub.update(cx, |hub, cx| {
                                                hub.clear_selected_project_imported_context(cx);
                                            });
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            // Split Main Content: Left Session List | Right Live Transcript Preview
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // Left Pane: Discovered Conversations List + Multi-Select Toolbar
                    .child(
                        v_flex()
                            .w(gpui_kit::rems(25.))
                            .flex_shrink_0()
                            .h_full()
                            .bg(bg_sidebar())
                            .border_r_1()
                            .border_color(border_subtle())
                            // Selection & One-Click Project Import Mini Toolbar
                            .when(!filtered.is_empty(), |el| {
                                let vis_count = filtered.len();
                                let sel_all_ids = visible_ids.clone();
                                let proj_import_list = visible_for_project_import.clone();
                                let proj_import_count = proj_import_list.len();
                                let proj_label_btn = active_project_label.clone();
                                el.child(
                                    h_flex()
                                        .px_2p5()
                                        .py_1p5()
                                        .bg(bg_rail())
                                        .border_b_1()
                                        .border_color(border_subtle())
                                        .items_center()
                                        .justify_between()
                                        .gap_1p5()
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(if checked_count > 0 {
                                                            accent()
                                                        } else {
                                                            text_muted()
                                                        })
                                                        .child(if checked_count > 0 {
                                                            format!("{checked_count} selected")
                                                        } else {
                                                            format!("{vis_count} chats")
                                                        }),
                                                )
                                                .child(
                                                    Button::new("ext-hist-select-toggle")
                                                        .ghost()
                                                        .small()
                                                        .label(if checked_count > 0 {
                                                            "Clear"
                                                        } else {
                                                            "Select"
                                                        })
                                                        .tooltip("Select top visible conversations for batch import")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if !this
                                                                    .ext_history_checked_ids
                                                                    .is_empty()
                                                                {
                                                                    this.ext_history_checked_ids
                                                                        .clear();
                                                                } else {
                                                                    for id in &sel_all_ids {
                                                                        this.ext_history_checked_ids
                                                                            .insert(id.clone());
                                                                    }
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                ),
                                        )
                                        .when(show_project_import_btn, |el2| {
                                            el2.child(
                                                Button::new("ext-hist-import-project-all")
                                                    .secondary()
                                                    .small()
                                                    .disabled(bulk_busy)
                                                    .icon(LucideIcon::Download)
                                                    .label(SharedString::from(format!(
                                                        "Import {proj_label_btn} ({proj_import_count})"
                                                    )))
                                                    .tooltip("Import all chats for this project into Tylos & save persistent Project Context")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.run_bulk_external_action(
                                                                proj_import_list.clone(),
                                                                BulkExternalAction::ImportTasksAndProjectContext,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                        }),
                                )
                            })
                            .child(if self.ext_history_fts_mode && !self.ext_history_query.trim().is_empty() {
                                let hits = self.ext_history_fts_hits.clone();
                                if hits.is_empty() {
                                    v_flex()
                                        .flex_1()
                                        .items_center()
                                        .justify_center()
                                        .gap_2()
                                        .p_6()
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_secondary())
                                                .child("No FTS5 full-text matches"),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .child("Click 'Index' above to index newly discovered transcripts."),
                                        )
                                        .into_any_element()
                                } else {
                                    div()
                                        .id("ext-history-fts-scroll")
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_y_scrollbar()
                                        .p_1p5()
                                        .child(
                                            v_flex()
                                                .gap_1()
                                                .children(hits.into_iter().enumerate().map(|(hix, hit)| {
                                                    let is_sel = selected_id.as_deref()
                                                        == Some(hit.session_id.as_str());
                                                    let sid = hit.session_id.clone();
                                                    v_flex()
                                                        .id(("ext-fts-hit", hix))
                                                        .px_2p5()
                                                        .py_2()
                                                        .gap_1()
                                                        .rounded(px(6.))
                                                        .cursor_pointer()
                                                        .bg(if is_sel { bg_elevated() } else { bg_canvas() })
                                                        .border_1()
                                                        .border_color(if is_sel { accent() } else { border_subtle() })
                                                        .hover(|s| s.bg(bg_elevated()))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(summary) = this
                                                                .all_external_session_summaries()
                                                                .into_iter()
                                                                .find(|s| s.id == sid)
                                                            {
                                                                this.select_external_session_for_preview(summary, cx);
                                                            }
                                                        }))
                                                        .child(
                                                            h_flex()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .child(
                                                                    div()
                                                                        .px_1p5()
                                                                        .rounded(px(4.))
                                                                        .bg(accent_bg())
                                                                        .text_size(text_badge())
                                                                        .text_color(accent())
                                                                        .child(SharedString::from(hit.source)),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(text_body())
                                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                        .text_color(text_primary())
                                                                        .truncate()
                                                                        .child(SharedString::from(hit.title)),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_secondary())
                                                                .child(SharedString::from(hit.snippet)),
                                                        )
                                                })),
                                        )
                                        .into_any_element()
                                }
                            } else if self.ext_history_loading && total_count == 0 {
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .p_6()
                                    .child(Spinner::new().small().color(accent()))
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .child("Scanning Antigravity, Codex/ChatGPT, Cursor, Claude, OpenCode…"),
                                    )
                                    .into_any_element()
                            } else if filtered.is_empty() {
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .p_6()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_secondary())
                                            .child("No matching conversations"),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child(if ws_only {
                                                "Try switching to 'All Projects', pick a project chip above, or click 'Import File…'."
                                            } else {
                                                "Adjust your search filter or click 'Import File…' to load an export."
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                let rendered_cap = 80usize;
                                let total_filtered = filtered.len();
                                div()
                                    .id("ext-history-list-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .p_1p5()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .children(filtered.iter().take(rendered_cap).enumerate().map(
                                                |(ix, item)| {
                                                    let is_sel = selected_id.as_deref()
                                                        == Some(item.id.as_str());
                                                    let is_checked = self
                                                        .ext_history_checked_ids
                                                        .contains(&item.id);
                                                    let is_attached = hub_read
                                                        .has_attached_external_context(&item.id, cx);
                                                    let is_imported =
                                                        imported_ids.contains(&item.id);
                                                    let is_saved_ctx =
                                                        saved_ctx_ids.contains(item.id.as_str());
                                                    let matches_ws =
                                                        matching_ws_ids.contains(&item.id);
                                                    let ws_lbl = item.workspace_display_label();
                                                    let age = format_relative_time_short(
                                                        item.updated_at_unix,
                                                        now_unix,
                                                    );
                                                    let badge = item.source.short_badge();
                                                    let badge_color = source_badge_color(item.source);
                                                    let art_count = item.artifact_paths.len();
                                                    let item_click = item.clone();
                                                    let item_check_id = item.id.clone();
                                                    let item_title = item.title.clone();

                                                    h_flex()
                                                        .id(("ext-hist-row", ix))
                                                        .w_full()
                                                        .px_2()
                                                        .py_2()
                                                        .gap_2()
                                                        .rounded(px(6.))
                                                        .items_start()
                                                        .cursor_pointer()
                                                        .bg(if is_sel {
                                                            bg_elevated()
                                                        } else {
                                                            bg_sidebar()
                                                        })
                                                        .hover(|s| s.bg(bg_surface()))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.select_external_session_for_preview(
                                                                    item_click.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        // Multi-select checkbox
                                                        .child(
                                                            div()
                                                                .id(("ext-hist-chk", ix))
                                                                .mt_0p5()
                                                                .w(px(16.))
                                                                .h(px(16.))
                                                                .rounded(px(4.))
                                                                .bg(if is_checked {
                                                                    accent_bg()
                                                                } else {
                                                                    bg_canvas()
                                                                })
                                                                .border_1()
                                                                .border_color(if is_checked {
                                                                    accent()
                                                                } else {
                                                                    border_strong()
                                                                })
                                                                .flex()
                                                                .items_center()
                                                                .justify_center()
                                                                .flex_shrink_0()
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        if !this
                                                                            .ext_history_checked_ids
                                                                            .remove(&item_check_id)
                                                                        {
                                                                            this.ext_history_checked_ids
                                                                                .insert(
                                                                                    item_check_id
                                                                                        .clone(),
                                                                                );
                                                                        }
                                                                        cx.notify();
                                                                    },
                                                                ))
                                                                .when(is_checked, |d| {
                                                                    d.child(
                                                                        Icon::new(LucideIcon::Check)
                                                                            .size(px(11.))
                                                                            .text_color(accent()),
                                                                    )
                                                                }),
                                                        )
                                                        .child(
                                                            v_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .gap_1()
                                                                .child(
                                                                    h_flex()
                                                                        .w_full()
                                                                        .items_center()
                                                                        .justify_between()
                                                                        .gap_1p5()
                                                                        .child(
                                                                            h_flex()
                                                                                .gap_1p5()
                                                                                .items_center()
                                                                                .min_w_0()
                                                                                .flex_1()
                                                                                .child(
                                                                                    div()
                                                                                        .px_1()
                                                                                        .py(px(1.))
                                                                                        .rounded(px(3.))
                                                                                        .bg(bg_canvas())
                                                                                        .border_1()
                                                                                        .border_color(
                                                                                            border_subtle(),
                                                                                        )
                                                                                        .font_family(
                                                                                            mono_font_family(),
                                                                                        )
                                                                                        .text_size(text_badge())
                                                                                        .font_weight(
                                                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                                                        )
                                                                                        .text_color(
                                                                                            badge_color,
                                                                                        )
                                                                                        .flex_shrink_0()
                                                                                        .child(badge),
                                                                                )
                                                                                .child(
                                                                                    div()
                                                                                        .flex_1()
                                                                                        .min_w_0()
                                                                                        .text_size(text_body())
                                                                                        .font_weight(
                                                                                            if is_sel {
                                                                                                gpui_kit::FontWeight::SEMIBOLD
                                                                                            } else {
                                                                                                gpui_kit::FontWeight::MEDIUM
                                                                                            },
                                                                                        )
                                                                                        .text_color(
                                                                                            text_primary(),
                                                                                        )
                                                                                        .truncate()
                                                                                        .child(
                                                                                            SharedString::from(
                                                                                                item_title,
                                                                                            ),
                                                                                        ),
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(text_badge())
                                                                                .text_color(text_muted())
                                                                                .flex_shrink_0()
                                                                                .child(SharedString::from(
                                                                                    age,
                                                                                )),
                                                                        ),
                                                                )
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .justify_between()
                                                                        .child(
                                                                            h_flex()
                                                                                .gap_1p5()
                                                                                .items_center()
                                                                                .min_w_0()
                                                                                .flex_1()
                                                                                .when_some(
                                                                                    ws_lbl,
                                                                                    |el2, w| {
                                                                                        el2.child(
                                                                                            h_flex()
                                                                                                .gap_1()
                                                                                                .items_center()
                                                                                                .min_w_0()
                                                                                                .when(
                                                                                                    matches_ws,
                                                                                                    |el3| {
                                                                                                        el3.child(
                                                                                                            div()
                                                                                                                .w(px(5.))
                                                                                                                .h(px(5.))
                                                                                                                .rounded(px(99.))
                                                                                                                .bg(success())
                                                                                                                .flex_shrink_0(),
                                                                                                        )
                                                                                                    },
                                                                                                )
                                                                                                .child(
                                                                                                    div()
                                                                                                        .text_size(text_meta())
                                                                                                        .text_color(if matches_ws {
                                                                                                            text_secondary()
                                                                                                        } else {
                                                                                                            text_muted()
                                                                                                        })
                                                                                                        .truncate()
                                                                                                        .child(SharedString::from(w)),
                                                                                                ),
                                                                                        )
                                                                                    },
                                                                                )
                                                                                .when(
                                                                                    art_count > 0,
                                                                                    |el2| {
                                                                                        el2.child(
                                                                                            div()
                                                                                                .text_size(text_badge())
                                                                                                .text_color(text_muted())
                                                                                                .flex_shrink_0()
                                                                                                .child(format!(
                                                                                                    "· {art_count} doc{}",
                                                                                                    if art_count == 1 { "" } else { "s" }
                                                                                                )),
                                                                                        )
                                                                                    },
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            h_flex()
                                                                                .gap_1()
                                                                                .items_center()
                                                                                .flex_shrink_0()
                                                                                .when(is_imported, |el2| {
                                                                                    el2.child(
                                                                                        div()
                                                                                            .px_1()
                                                                                            .rounded(px(3.))
                                                                                            .bg(bg_canvas())
                                                                                            .text_size(text_badge())
                                                                                            .text_color(success())
                                                                                            .child("Imported"),
                                                                                    )
                                                                                })
                                                                                .when(is_saved_ctx, |el2| {
                                                                                    el2.child(
                                                                                        div()
                                                                                            .px_1()
                                                                                            .rounded(px(3.))
                                                                                            .bg(accent_bg())
                                                                                            .text_size(text_badge())
                                                                                            .text_color(accent())
                                                                                            .child("Ctx"),
                                                                                    )
                                                                                })
                                                                                .when(is_attached, |el2| {
                                                                                    el2.child(
                                                                                        div()
                                                                                            .px_1()
                                                                                            .rounded(px(3.))
                                                                                            .bg(bg_canvas())
                                                                                            .text_size(text_badge())
                                                                                            .text_color(accent())
                                                                                            .child("Attached"),
                                                                                    )
                                                                                }),
                                                                        ),
                                                                ),
                                                        )
                                                },
                                            ))
                                            .when(total_filtered > rendered_cap, |el_more| {
                                                el_more.child(
                                                    div()
                                                        .px_2p5()
                                                        .py_2()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .child(format!(
                                                            "Showing {rendered_cap} of {total_filtered} chats — narrow by search, source, or project."
                                                        )),
                                                )
                                            }),
                                    )
                                    .into_any_element()
                            }),
                    )
                    // Right Pane: Full Transcript Preview + Single/Batch Actions
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(bg_canvas())
                            .child(if self.ext_history_preview_loading {
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .child(Spinner::new().small().color(accent()))
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .child("Loading transcript…"),
                                    )
                                    .into_any_element()
                            } else if let Some(transcript) = preview_opt {
                                let sum = &transcript.summary;
                                let native_resume =
                                    sum.source.matches_profile_id(&active_profile_id);
                                let art_names: Vec<String> = transcript
                                    .artifacts
                                    .iter()
                                    .map(|a| {
                                        let kb = (a.content.len() / 1024).max(1);
                                        format!("{} ({kb} KB)", a.name)
                                    })
                                    .collect();
                                let plan_step_total = transcript.plan_steps.len();
                                let plan_step_done = transcript
                                    .plan_steps
                                    .iter()
                                    .filter(|s| s.status == tylos_workspace::PlanStepStatus::Done)
                                    .count();
                                let ws_meta = sum
                                    .workspace_paths
                                    .first()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "External / Export".to_string());
                                let msg_count = transcript.messages.len();
                                let preview_turns: Vec<_> = transcript
                                    .messages
                                    .iter()
                                    .rev()
                                    .take(36)
                                    .rev()
                                    .cloned()
                                    .collect();
                                let omitted = msg_count.saturating_sub(preview_turns.len());

                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    // Preview Metadata Header
                                    .child(
                                        v_flex()
                                            .px_4()
                                            .py_3()
                                            .gap_1()
                                            .border_b_1()
                                            .border_color(border_subtle())
                                            .child(
                                                div()
                                                    .text_size(text_heading())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .truncate()
                                                    .child(SharedString::from(sum.title.clone())),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .child(SharedString::from(
                                                        sum.source.label().to_string(),
                                                    ))
                                                    .child("·")
                                                    .child(SharedString::from(format!(
                                                        "{msg_count} messages"
                                                    )))
                                                    .when(plan_step_total > 0, |el2| {
                                                        el2.child("·").child(SharedString::from(
                                                            format!(
                                                                "Plan ({plan_step_done}/{plan_step_total})"
                                                            ),
                                                        ))
                                                    })
                                                    .when_some(sum.model.clone(), |el2, m| {
                                                        el2.child("·")
                                                            .child(SharedString::from(m))
                                                    })
                                                    .when_some(sum.git_branch.clone(), |el2, br| {
                                                        el2.child("·")
                                                            .child(SharedString::from(br))
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child(SharedString::from(ws_meta)),
                                            )
                                            .when(!art_names.is_empty(), |el2| {
                                                let names_str = art_names.join(", ");
                                                el2.child(
                                                    h_flex()
                                                        .id("ext-hist-toggle-artifacts")
                                                        .mt_1()
                                                        .px_2()
                                                        .py_1()
                                                        .gap_1p5()
                                                        .rounded(px(5.))
                                                        .bg(bg_surface())
                                                        .border_1()
                                                        .border_color(if include_artifacts {
                                                            border_strong()
                                                        } else {
                                                            border_subtle()
                                                        })
                                                        .items_center()
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.ext_history_include_artifacts =
                                                                !this.ext_history_include_artifacts;
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            Icon::new(if include_artifacts {
                                                                LucideIcon::Check
                                                            } else {
                                                                LucideIcon::Square
                                                            })
                                                            .size(icon_xs())
                                                            .text_color(if include_artifacts {
                                                                accent()
                                                            } else {
                                                                text_muted()
                                                            }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_secondary())
                                                                .truncate()
                                                                .child(SharedString::from(format!(
                                                                    "Include {} artifact(s): {names_str}",
                                                                    art_names.len()
                                                                ))),
                                                        ),
                                                )
                                            }),
                                    )
                                    // Scrollable Transcript Turns
                                    .child(
                                        div()
                                            .id("ext-history-preview-scroll")
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scrollbar()
                                            .px_4()
                                            .py_3()
                                            .child(
                                                v_flex()
                                                    .gap_2p5()
                                                    .when(omitted > 0, |el2| {
                                                        el2.child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_muted())
                                                                .child(format!(
                                                                    "… {omitted} earlier message(s) omitted in preview (preserved on import)"
                                                                )),
                                                        )
                                                    })
                                                    .children(preview_turns.into_iter().map(
                                                        |msg| {
                                                            let is_user = msg.role
                                                                == PersistedMessageRole::User;
                                                            let is_sys = msg.role
                                                                == PersistedMessageRole::System;
                                                            let snippet: String =
                                                                msg.content.chars().take(1_200).collect();
                                                            let more =
                                                                msg.content.chars().count() > 1_200;
                                                            let display = if more {
                                                                format!("{snippet}… (full text preserved on import)")
                                                            } else {
                                                                snippet
                                                            };
                                                            let tc_count = msg.tool_calls.len();
                                                            v_flex()
                                                                .w_full()
                                                                .px_2p5()
                                                                .py_2()
                                                                .gap_1()
                                                                .rounded(px(6.))
                                                                .bg(if is_sys {
                                                                    accent_bg()
                                                                } else if is_user {
                                                                    bg_surface()
                                                                } else {
                                                                    bg_canvas()
                                                                })
                                                                .when(is_user || is_sys, |d| {
                                                                    d.border_1()
                                                                        .border_color(border_subtle())
                                                                })
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .child(
                                                                            div()
                                                                                .text_size(text_meta())
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    if is_sys {
                                                                                        accent()
                                                                                    } else if is_user {
                                                                                        text_primary()
                                                                                    } else {
                                                                                        text_muted()
                                                                                    },
                                                                                )
                                                                                .child(if is_sys {
                                                                                    "Prior Context"
                                                                                } else if is_user {
                                                                                    "You"
                                                                                } else {
                                                                                    "Assistant"
                                                                                }),
                                                                        )
                                                                        .when(tc_count > 0, |el3| {
                                                                            el3.child(
                                                                                div()
                                                                                    .text_size(text_badge())
                                                                                    .text_color(
                                                                                        text_muted(),
                                                                                    )
                                                                                    .child(format!(
                                                                                        "· {tc_count} tool call{}",
                                                                                        if tc_count == 1 { "" } else { "s" }
                                                                                    )),
                                                                            )
                                                                        }),
                                                                )
                                                                .when(
                                                                    !display.trim().is_empty(),
                                                                    |el3| {
                                                                        el3.child(
                                                                            div()
                                                                                .text_size(text_body())
                                                                                .text_color(
                                                                                    if is_user {
                                                                                        text_primary()
                                                                                    } else {
                                                                                        text_secondary()
                                                                                    },
                                                                                )
                                                                                .child(
                                                                                    SharedString::from(
                                                                                        display,
                                                                                    ),
                                                                                ),
                                                                        )
                                                                    },
                                                                )
                                                        },
                                                    )),
                                            ),
                                    )
                                    // Bottom Action Footer (switches cleanly between Batch & Single mode)
                                    .child(if bulk_busy {
                                        h_flex()
                                            .px_4()
                                            .py_2p5()
                                            .bg(bg_rail())
                                            .border_t_1()
                                            .border_color(border_subtle())
                                            .items_center()
                                            .gap_2()
                                            .child(Spinner::new().small().color(accent()))
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(text_secondary())
                                                    .child("Importing selected chats & syncing persistent Project Context…"),
                                            )
                                            .into_any_element()
                                    } else if checked_count > 0 {
                                        let bulk_attach = checked_summaries.clone();
                                        let bulk_ctx = checked_summaries.clone();
                                        let bulk_import = checked_summaries.clone();
                                        h_flex()
                                            .px_4()
                                            .py_2p5()
                                            .bg(bg_rail())
                                            .border_t_1()
                                            .border_color(border_subtle())
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(text_meta())
                                                    .text_color(accent())
                                                    .truncate()
                                                    .child(format!(
                                                        "{checked_count} conversation(s) selected for batch import"
                                                    )),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .flex_shrink_0()
                                                    .child(
                                                        Button::new("ext-hist-bulk-attach")
                                                            .secondary()
                                                            .small()
                                                            .icon(LucideIcon::Plus)
                                                            .label(format!("Attach ({checked_count})"))
                                                            .tooltip("Attach all selected chats as chips in current composer")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.run_bulk_external_action(
                                                                        bulk_attach.clone(),
                                                                        BulkExternalAction::AttachToComposer,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("ext-hist-bulk-ctx")
                                                            .secondary()
                                                            .small()
                                                            .icon(LucideIcon::BookOpen)
                                                            .label(format!("Project Context ({checked_count})"))
                                                            .tooltip("Save selected chats as persistent Project Context auto-loaded into every new chat")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.run_bulk_external_action(
                                                                        bulk_ctx.clone(),
                                                                        BulkExternalAction::SaveProjectContextOnly,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("ext-hist-bulk-import")
                                                            .primary()
                                                            .small()
                                                            .icon(LucideIcon::Download)
                                                            .label(format!("Import {checked_count} to Project"))
                                                            .tooltip("Import selected chats into project history AND sync persistent Project Context")
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.run_bulk_external_action(
                                                                        bulk_import.clone(),
                                                                        BulkExternalAction::ImportTasksAndProjectContext,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .into_any_element()
                                    } else {
                                        h_flex()
                                            .px_4()
                                            .py_2p5()
                                            .bg(bg_rail())
                                            .border_t_1()
                                            .border_color(border_subtle())
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(text_meta())
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child(if native_resume {
                                                        "Native session resume ready with your active agent"
                                                    } else {
                                                        "Cross-agent handoff ready — continue with any Tylos agent"
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .flex_shrink_0()
                                                    .child(
                                                        Button::new("ext-hist-attach-ctx")
                                                            .secondary()
                                                            .small()
                                                            .icon(if preview_is_attached {
                                                                LucideIcon::Check
                                                            } else {
                                                                LucideIcon::Plus
                                                            })
                                                            .label(if preview_is_attached {
                                                                "Attached"
                                                            } else {
                                                                "Attach"
                                                            })
                                                            .tooltip("Pin this conversation as background context in your current chat")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.toggle_attach_preview_as_context(cx);
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("ext-hist-save-proj-ctx")
                                                            .secondary()
                                                            .small()
                                                            .icon(if preview_is_saved_ctx {
                                                                LucideIcon::Check
                                                            } else {
                                                                LucideIcon::BookOpen
                                                            })
                                                            .label(if preview_is_saved_ctx {
                                                                "In Project Ctx"
                                                            } else {
                                                                "Save as Project Ctx"
                                                            })
                                                            .tooltip("Save to persistent Project Context so every new chat in this project automatically knows this context")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.toggle_save_preview_to_project_context(cx);
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("ext-hist-continue")
                                                            .primary()
                                                            .small()
                                                            .icon(LucideIcon::ArrowRight)
                                                            .label(if preview_is_imported {
                                                                "Open & Continue"
                                                            } else {
                                                                "Continue in Tylos"
                                                            })
                                                            .tooltip("Import full history into Tylos Chat and continue seamlessly")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.continue_preview_in_tylos(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .into_any_element()
                                    })
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .p_6()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_secondary())
                                            .child("Select a conversation to preview"),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child("Pick any project above to browse & batch-import chats from Antigravity, Cursor, Codex/ChatGPT, Claude Code, OpenCode, or Gemini CLI."),
                                    )
                                    .into_any_element()
                            }),
                    ),
            )
    }
}

fn source_badge_color(src: ExternalHistorySource) -> gpui_kit::Hsla {
    match src {
        ExternalHistorySource::Antigravity => accent(),
        ExternalHistorySource::Codex | ExternalHistorySource::ChatGptExport => success(),
        ExternalHistorySource::Cursor => info(),
        ExternalHistorySource::ClaudeCode => warning(),
        ExternalHistorySource::OpenCode | ExternalHistorySource::GeminiCli => text_secondary(),
    }
}
