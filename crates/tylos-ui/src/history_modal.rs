//! Split-pane Universal External Chat History & Cross-Agent Context Modal
//! (`OverlayMode::ExternalHistory`) discovering local history from Antigravity,
//! Codex / ChatGPT, Cursor, Claude Code, OpenCode, Gemini CLI, plus ChatGPT/Claude
//! Web export files (`conversations.json`, `.jsonl`, `.md`).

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
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tylos_agent::{
    ExternalChatSessionSummary, ExternalHistorySource, discover_all_external_sessions,
    load_external_transcript, parse_export_file_transcripts,
};
use tylos_workspace::PersistedMessageRole;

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
        } else if self.ext_history_selected_id.is_none() {
            self.select_first_visible_external_session(cx);
        }
        cx.notify();
    }

    pub fn refresh_external_history_sessions(&mut self, cx: &mut Context<Self>) {
        if self.ext_history_loading {
            return;
        }
        self.ext_history_loading = true;
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let discovered = rt
                .spawn_blocking(discover_all_external_sessions)
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                view.ext_history_loading = false;
                view.ext_history_last_scan = Some(Instant::now());
                view.ext_history_sessions = discovered;

                // Default to "This Workspace" when at least 1 session matches active roots,
                // otherwise fall back smoothly to "All Projects" so the modal is immediately useful.
                let active_roots = view.active_workspace_root_paths();
                let has_ws_match = !active_roots.is_empty()
                    && view
                        .ext_history_sessions
                        .iter()
                        .any(|s| s.matches_workspace_roots(&active_roots));
                if view.ext_history_selected_id.is_none() {
                    view.ext_history_workspace_only = has_ws_match;
                }
                view.select_first_visible_external_session(cx);
                cx.notify();
            });
        })
        .detach();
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

    fn filtered_external_sessions(&self) -> Vec<ExternalChatSessionSummary> {
        let active_roots = self.active_workspace_root_paths();
        let q = self.ext_history_query.trim().to_ascii_lowercase();
        let all = self.all_external_session_summaries();

        let mut list: Vec<ExternalChatSessionSummary> = all
            .into_iter()
            .filter(|s| {
                if let Some(src) = self.ext_history_source_filter
                    && s.source != src
                {
                    return false;
                }
                if self.ext_history_workspace_only
                    && s.source != ExternalHistorySource::ChatGptExport
                    && !s.matches_workspace_roots(&active_roots)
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

        // Sort matching-workspace sessions first when viewing All Projects, then freshest.
        list.sort_by(|a, b| {
            let am = a.matches_workspace_roots(&active_roots);
            let bm = b.matches_workspace_roots(&active_roots);
            bm.cmp(&am)
                .then_with(|| b.updated_at_unix.cmp(&a.updated_at_unix))
        });
        list
    }

    fn select_first_visible_external_session(&mut self, cx: &mut Context<Self>) {
        let filtered = self.filtered_external_sessions();
        if let Some(cur_id) = self.ext_history_selected_id.as_deref()
            && filtered.iter().any(|s| s.id == cur_id)
        {
            return;
        }
        if let Some(first) = filtered.first().cloned() {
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
                    view.ext_history_source_filter = Some(ExternalHistorySource::ChatGptExport);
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
            // Ensure AI drawer is visible when working in IDE mode so user sees their chip immediately.
            if !self.dual_mode.agent_hub_active {
                self.dual_mode.ai_drawer_visible = true;
            }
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

    pub fn render_external_history_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_roots = self.active_workspace_root_paths();
        let all_sessions = self.all_external_session_summaries();
        let filtered = self.filtered_external_sessions();
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let ws_match_count = all_sessions
            .iter()
            .filter(|s| s.matches_workspace_roots(&active_roots))
            .count();
        let total_count = all_sessions.len();

        let mut source_counts: HashMap<ExternalHistorySource, usize> = HashMap::new();
        for s in &all_sessions {
            if self.ext_history_workspace_only
                && s.source != ExternalHistorySource::ChatGptExport
                && !s.matches_workspace_roots(&active_roots)
            {
                continue;
            }
            *source_counts.entry(s.source).or_insert(0) += 1;
        }

        let mut source_tabs: Vec<ExternalHistorySource> =
            ExternalHistorySource::ALL_LOCAL.to_vec();
        if !self.ext_history_imported_files.is_empty() {
            source_tabs.push(ExternalHistorySource::ChatGptExport);
        }

        let attached_count = self
            .agent_hub
            .read(cx)
            .chat_view
            .read(cx)
            .attached_contexts
            .len();
        let active_profile_id = self
            .agent_hub
            .read(cx)
            .chat_view
            .read(cx)
            .selected_profile_id
            .clone();

        let selected_id = self.ext_history_selected_id.clone();
        let preview_opt = self.ext_history_preview.clone();
        let preview_is_attached = preview_opt.as_ref().is_some_and(|p| {
            self.agent_hub
                .read(cx)
                .has_attached_external_context(&p.summary.id, cx)
        });
        let include_artifacts = self.ext_history_include_artifacts;
        let ws_only = self.ext_history_workspace_only;

        v_flex()
            .id("ext-history-modal")
            .w(px(940.))
            .h(px(620.))
            .max_w(px(1080.))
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
                    .h(px(44.))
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
                            .child(
                                Icon::new(LucideIcon::Clock)
                                    .size(px(14.))
                                    .text_color(text_secondary()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("Chat History & Context"),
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
                                        .text_size(px(10.5))
                                        .text_color(accent())
                                        .child(format!("{attached_count} attached")),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            // Workspace Scope Toggle
                            .when(!active_roots.is_empty(), |el| {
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
                                                .text_size(px(11.))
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
                                                .text_size(px(11.))
                                                .bg(if !ws_only {
                                                    bg_elevated()
                                                } else {
                                                    bg_canvas()
                                                })
                                                .text_color(if !ws_only {
                                                    text_primary()
                                                } else {
                                                    text_muted()
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.ext_history_workspace_only = false;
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
                                Button::new("ext-hist-import-file")
                                    .secondary()
                                    .xsmall()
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
                                    .xsmall()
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
                                    .xsmall()
                                    .icon(LucideIcon::X)
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay = OverlayMode::None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Search & Source Filter Bar
            .child(
                v_flex()
                    .px_3p5()
                    .py_2()
                    .gap_2()
                    .bg(bg_surface())
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(Input::new(&self.ext_history_search_input).cleanable(true))
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .items_center()
                            .child(
                                Button::new("ext-src-all")
                                    .xsmall()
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
                                            .xsmall()
                                            .with_variant(if active {
                                                gpui_kit::component::button::ButtonVariant::Primary
                                            } else {
                                                gpui_kit::component::button::ButtonVariant::Ghost
                                            })
                                            .label(format!("{} ({cnt})", src.label()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.ext_history_source_filter = Some(src);
                                                this.select_first_visible_external_session(cx);
                                                cx.notify();
                                            })),
                                    )
                                },
                            )),
                    ),
            )
            // Split Main Content: Left Session List | Right Live Transcript Preview
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // Left Pane: Discovered Conversations List
                    .child(
                        v_flex()
                            .w(px(365.))
                            .flex_shrink_0()
                            .h_full()
                            .bg(bg_sidebar())
                            .border_r_1()
                            .border_color(border_subtle())
                            .child(if self.ext_history_loading && all_sessions.is_empty() {
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .p_6()
                                    .child(Spinner::new().small().color(accent()))
                                    .child(
                                        div()
                                            .text_xs()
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
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_secondary())
                                            .child("No matching conversations"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(text_muted())
                                            .child(if ws_only {
                                                "Try switching to 'All Projects' or import a ChatGPT conversations.json file."
                                            } else {
                                                "Adjust your search filter or click 'Import File…' to load an export."
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .id("ext-history-list-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .p_1p5()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .children(filtered.into_iter().take(120).enumerate().map(
                                                |(ix, item)| {
                                                    let is_sel = selected_id.as_deref()
                                                        == Some(item.id.as_str());
                                                    let is_attached = self
                                                        .agent_hub
                                                        .read(cx)
                                                        .has_attached_external_context(&item.id, cx);
                                                    let matches_ws =
                                                        item.matches_workspace_roots(&active_roots);
                                                    let ws_lbl = item.workspace_display_label();
                                                    let age = format_relative_time_short(
                                                        item.updated_at_unix,
                                                        now_unix,
                                                    );
                                                    let badge = item.source.short_badge();
                                                    let badge_color = source_badge_color(item.source);
                                                    let art_count = item.artifact_paths.len();
                                                    let item_click = item.clone();

                                                    v_flex()
                                                        .id(("ext-hist-row", ix))
                                                        .w_full()
                                                        .px_2p5()
                                                        .py_2()
                                                        .gap_1()
                                                        .rounded(px(6.))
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
                                                                                    "Consolas",
                                                                                )
                                                                                .text_size(px(9.))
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
                                                                                .text_xs()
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
                                                                                        item.title,
                                                                                    ),
                                                                                ),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(px(10.))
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
                                                                                                .text_size(px(10.5))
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
                                                                                        .text_size(px(10.))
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
                                                                .when(is_attached, |el2| {
                                                                    el2.child(
                                                                        div()
                                                                            .px_1()
                                                                            .rounded(px(3.))
                                                                            .bg(bg_canvas())
                                                                            .text_size(px(9.5))
                                                                            .text_color(accent())
                                                                            .flex_shrink_0()
                                                                            .child("Attached"),
                                                                    )
                                                                }),
                                                        )
                                                },
                                            )),
                                    )
                                    .into_any_element()
                            }),
                    )
                    // Right Pane: Full Transcript Preview + Actions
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
                                            .text_xs()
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
                                    .map(|(n, _)| n.clone())
                                    .collect();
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
                                                    .text_sm()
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
                                                    .text_size(px(11.))
                                                    .text_color(text_muted())
                                                    .child(SharedString::from(
                                                        sum.source.label().to_string(),
                                                    ))
                                                    .child("·")
                                                    .child(SharedString::from(format!(
                                                        "{msg_count} messages"
                                                    )))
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
                                                    .text_size(px(10.5))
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
                                                            .size(px(11.))
                                                            .text_color(if include_artifacts {
                                                                accent()
                                                            } else {
                                                                text_muted()
                                                            }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(11.))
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
                                                                .text_size(px(10.5))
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
                                                            let snippet: String =
                                                                msg.content.chars().take(700).collect();
                                                            let more =
                                                                msg.content.chars().count() > 700;
                                                            let display = if more {
                                                                format!("{snippet}…")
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
                                                                .bg(if is_user {
                                                                    bg_surface()
                                                                } else {
                                                                    bg_canvas()
                                                                })
                                                                .when(is_user, |d| {
                                                                    d.border_1()
                                                                        .border_color(border_subtle())
                                                                })
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .child(
                                                                            div()
                                                                                .text_size(px(10.5))
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    if is_user {
                                                                                        text_primary()
                                                                                    } else {
                                                                                        text_muted()
                                                                                    },
                                                                                )
                                                                                .child(if is_user {
                                                                                    "You"
                                                                                } else {
                                                                                    "Assistant"
                                                                                }),
                                                                        )
                                                                        .when(tc_count > 0, |el3| {
                                                                            el3.child(
                                                                                div()
                                                                                    .text_size(px(10.))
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
                                                                                .text_xs()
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
                                    // Bottom Action Footer
                                    .child(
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
                                                    .text_size(px(11.))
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
                                                    .gap_2()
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
                                                                "Attached as Context"
                                                            } else {
                                                                "Attach as Context"
                                                            })
                                                            .tooltip("Pin this conversation as background context in your current chat (supports attaching multiple chats)")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.toggle_attach_preview_as_context(cx);
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("ext-hist-continue")
                                                            .primary()
                                                            .small()
                                                            .icon(LucideIcon::ArrowRight)
                                                            .label("Continue in Tylos")
                                                            .tooltip("Import full history into Tylos Chat and continue seamlessly")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.continue_preview_in_tylos(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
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
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_secondary())
                                            .child("Select a conversation to preview"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(text_muted())
                                            .child("Continue any conversation in Tylos, or attach multiple chats from Antigravity, Codex/ChatGPT, Cursor, Claude, and OpenCode as shared context."),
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
