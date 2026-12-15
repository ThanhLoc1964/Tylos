//! User-friendly native GitLab (cloud & self-hosted) + GitHub Actions CI/CD Pipelines
//! & Merge Request / PR viewer (`OverlayMode::GitPipelines`, `Ctrl+Alt+P`).
//!
//! Designed for clarity and zero-friction UX:
//! - Guided 2-step token onboarding right in place (opens the exact GitLab/GitHub token URL)
//! - Active Merge Request / PR hero card (showing `!iid`, `source -> target`, Auto-merge badge)
//! - Clean split-pane layout: recent pipelines list on the left, visual horizontal Stage -> Job
//!   graph + color-coded live Job Log viewer (with Errors-Only filter & 1-click "Fix with AI") on the right.

use crate::orca_modals::open_url_in_system_browser;
use crate::primitives::modal_viewport_size;
use crate::state::{OverlayMode, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClipboardItem, Context, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use std::sync::Arc;
use tylos_git::{
    PipelineAction, PipelineJob, PipelineRun, PipelineStatus, fetch_forge_pipelines,
    fetch_pipeline_job_log, fetch_pipeline_stages, format_failed_job_prompt,
    trigger_pipeline_action,
};
use tylos_workspace::{GitForgeKind, save_settings, send_os_notification};

/// Maps a [`PipelineStatus`] to a consistent semantic color across Status Bar, Git Panel & Modal.
pub fn pipeline_status_color(status: PipelineStatus) -> Hsla {
    match status {
        PipelineStatus::Running => accent(),
        PipelineStatus::Pending | PipelineStatus::Warning => warning(),
        PipelineStatus::Passed => success(),
        PipelineStatus::Failed => danger(),
        PipelineStatus::Manual => info(),
        PipelineStatus::Canceled | PipelineStatus::Skipped | PipelineStatus::Other => text_muted(),
    }
}

/// Formats seconds into compact human duration (`42s`, `3m 12s`, `1h 04m`).
pub fn format_pipeline_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Classifies a CI log line for quick visual error/warning scanning.
fn is_error_log_line(lower: &str) -> bool {
    lower.contains("error:")
        || lower.contains("error[")
        || lower.contains("fatal:")
        || lower.contains("failed")
        || lower.contains("exception")
        || lower.contains("traceback")
        || lower.contains("panic")
        || lower.contains("err!")
        || lower.contains("syntaxerror")
        || lower.contains("parse error")
}

fn is_warning_log_line(lower: &str) -> bool {
    lower.contains("warning:") || lower.contains("warn:") || lower.contains("deprecated")
}

/// Formats an ISO-8601 timestamp prefix into a compact readable date/time (`MM-DD HH:MM`).
fn format_compact_iso_time(raw: &str) -> String {
    if raw.len() >= 16 && raw.as_bytes().get(10) == Some(&b'T') {
        format!("{} {}", &raw[5..10], &raw[11..16])
    } else {
        raw.chars().take(16).collect()
    }
}

impl TylosAppView {
    /// Opens the dedicated visual CI/CD Pipelines & Merge Requests modal (`Ctrl+Alt+P`).
    pub fn open_git_pipelines_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = OverlayMode::GitPipelines;
        let _ = window;
        if self.pipelines_snapshot.is_none() || self.pipelines_error.is_some() {
            self.refresh_active_repo_pipelines(false, cx);
        } else {
            self.refresh_active_repo_pipelines(true, cx);
        }
        cx.notify();
    }

    /// Fetches GitLab/GitHub pipelines & active Merge Requests for the selected Git repository.
    /// When `silent` is true (background polling), network/auth issues never spam toast notifications.
    pub fn refresh_active_repo_pipelines(&mut self, silent: bool, cx: &mut Context<Self>) {
        let Some(repo_root) = self
            .repos
            .get(self.selected_repo)
            .map(|r| r.summary.root.clone())
        else {
            self.pipelines_snapshot = None;
            self.pipelines_error = Some("Open a Git repository to view CI/CD Pipelines.".to_string());
            return;
        };
        if self.pipelines_loading {
            return;
        }
        self.pipelines_loading = true;
        if !silent {
            self.pipelines_error = None;
            cx.notify();
        }

        let settings = self.settings.clone();
        let selected_pid = self.pipelines_selected_id;
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || fetch_forge_pipelines(&repo_root, &settings, selected_pid))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.pipelines_loading = false;
                match res {
                    Ok(Ok(snapshot)) => {
                        // Notify user via OS Toast when an active pipeline finishes (Running/Pending -> Passed/Failed).
                        if let Some(primary) = snapshot.primary_pipeline() {
                            let new_state = (primary.id, primary.status);
                            if let Some((prev_id, prev_status)) = view.pipelines_last_notified
                                && prev_id == primary.id
                                && prev_status.is_active()
                                && (primary.status.is_passed() || primary.status.is_failed())
                                && view.settings.notifications_enabled
                            {
                                let heading = if primary.status.is_passed() {
                                    format!("Pipeline {} passed", primary.display_number())
                                } else {
                                    format!("Pipeline {} failed", primary.display_number())
                                };
                                send_os_notification(
                                    &heading,
                                    &format!(
                                        "{} · branch `{}` ({})",
                                        snapshot.remote.project_path,
                                        primary.git_ref,
                                        primary.short_sha
                                    ),
                                );
                            }
                            view.pipelines_last_notified = Some(new_state);
                        }

                        // Preserve selected pipeline if still present; otherwise select the primary pipeline.
                        let next_sel_pipe = view
                            .pipelines_selected_id
                            .filter(|id| snapshot.pipelines.iter().any(|p| p.id == *id))
                            .or_else(|| snapshot.primary_pipeline().map(|p| p.id));
                        view.pipelines_selected_id = next_sel_pipe;

                        // Auto-select the first failed job (or first running/any job) so logs are 1 click away.
                        let auto_job = next_sel_pipe
                            .and_then(|pid| snapshot.pipelines.iter().find(|p| p.id == pid))
                            .and_then(|pipe| {
                                let all_jobs: Vec<&PipelineJob> =
                                    pipe.stages.iter().flat_map(|s| s.jobs.iter()).collect();
                                if let Some(cur_jid) = view.pipelines_selected_job_id
                                    && all_jobs.iter().any(|j| j.id == cur_jid)
                                {
                                    return Some(cur_jid);
                                }
                                all_jobs
                                    .iter()
                                    .find(|j| j.status.is_failed())
                                    .or_else(|| all_jobs.iter().find(|j| j.status.is_active()))
                                    .or_else(|| all_jobs.first())
                                    .map(|j| j.id)
                            });

                        let remote_for_log = snapshot.remote.clone();
                        let should_reload_log = auto_job.is_some()
                            && (auto_job != view.pipelines_selected_job_id
                                || view.pipelines_job_log.is_none()
                                || view.overlay == OverlayMode::GitPipelines);

                        view.pipelines_error = None;
                        view.pipelines_snapshot = Some(snapshot);

                        if let Some(jid) = auto_job {
                            view.pipelines_selected_job_id = Some(jid);
                            if should_reload_log && view.overlay == OverlayMode::GitPipelines {
                                view.load_pipeline_job_log_for(remote_for_log, jid, cx);
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        view.pipelines_error = Some(msg.clone());
                        if !silent {
                            view.set_notice(format!("Pipelines: {msg}"), true, cx);
                        }
                    }
                    Err(err) => {
                        let msg = format!("Pipelines task failed: {err}");
                        view.pipelines_error = Some(msg.clone());
                        if !silent {
                            view.set_notice(msg, true, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Selects a pipeline in the modal, lazily loading its Stage -> Job graph if not cached yet.
    pub fn select_pipeline_run(&mut self, pipeline_id: u64, cx: &mut Context<Self>) {
        self.pipelines_selected_id = Some(pipeline_id);
        self.pipelines_selected_job_id = None;
        self.pipelines_job_log = None;

        let needs_stages = self.pipelines_snapshot.as_ref().and_then(|snap| {
            let pipe = snap.pipelines.iter().find(|p| p.id == pipeline_id)?;
            if pipe.stages.is_empty() {
                Some(snap.remote.clone())
            } else {
                None
            }
        });

        if let Some(remote) = needs_stages {
            self.pipelines_stages_loading = true;
            cx.notify();
            let settings = self.settings.clone();
            let rt = Arc::clone(&self.tokio_rt);
            cx.spawn(async move |this, cx| {
                let res = rt
                    .spawn_blocking(move || fetch_pipeline_stages(&remote, pipeline_id, &settings))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.pipelines_stages_loading = false;
                    match res {
                        Ok(Ok(stages)) => {
                            if let Some(ref mut snap) = view.pipelines_snapshot
                                && let Some(pipe) =
                                    snap.pipelines.iter_mut().find(|p| p.id == pipeline_id)
                            {
                                pipe.stages = stages;
                                pipe.reconcile_warning_status();
                                let first_job = pipe
                                    .stages
                                    .iter()
                                    .flat_map(|s| s.jobs.iter())
                                    .find(|j| j.status.is_failed())
                                    .or_else(|| {
                                        pipe.stages.iter().flat_map(|s| s.jobs.iter()).next()
                                    })
                                    .map(|j| j.id);
                                let rem = snap.remote.clone();
                                if let Some(jid) = first_job {
                                    view.pipelines_selected_job_id = Some(jid);
                                    view.load_pipeline_job_log_for(rem, jid, cx);
                                }
                            }
                        }
                        Ok(Err(err)) => {
                            view.set_notice(
                                format!("Could not load jobs for #{pipeline_id}: {err}"),
                                true,
                                cx,
                            );
                        }
                        Err(err) => {
                            view.set_notice(format!("Job loader failed: {err}"), true, cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        } else if let Some((remote, first_job)) = self.pipelines_snapshot.as_ref().and_then(|snap| {
            let pipe = snap.pipelines.iter().find(|p| p.id == pipeline_id)?;
            let jid = pipe
                .stages
                .iter()
                .flat_map(|s| s.jobs.iter())
                .find(|j| j.status.is_failed())
                .or_else(|| pipe.stages.iter().flat_map(|s| s.jobs.iter()).next())
                .map(|j| j.id)?;
            Some((snap.remote.clone(), jid))
        }) {
            self.pipelines_selected_job_id = Some(first_job);
            self.load_pipeline_job_log_for(remote, first_job, cx);
        }
        cx.notify();
    }

    /// Loads live ANSI-cleaned trace logs for `job_id`.
    pub fn load_pipeline_job_log_for(
        &mut self,
        remote: tylos_git::GitForgeRemote,
        job_id: u64,
        cx: &mut Context<Self>,
    ) {
        self.pipelines_selected_job_id = Some(job_id);
        self.pipelines_job_log_loading = true;
        cx.notify();

        let settings = self.settings.clone();
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || fetch_pipeline_job_log(&remote, job_id, &settings))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.pipelines_selected_job_id != Some(job_id) {
                    return;
                }
                view.pipelines_job_log_loading = false;
                match res {
                    Ok(Ok(log_txt)) => {
                        view.pipelines_job_log = Some(if log_txt.trim().is_empty() {
                            "(No log output yet — job may still be queued or starting.)".to_string()
                        } else {
                            log_txt
                        });
                    }
                    Ok(Err(e)) => {
                        view.pipelines_job_log = Some(format!("Unable to fetch job log: {e}"));
                    }
                    Err(e) => {
                        view.pipelines_job_log = Some(format!("Log loader failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs a Retry / Cancel / Play control action and immediately refreshes the pipeline snapshot.
    pub fn execute_pipeline_action(&mut self, action: PipelineAction, cx: &mut Context<Self>) {
        let Some(remote) = self.pipelines_snapshot.as_ref().map(|s| s.remote.clone()) else {
            return;
        };
        let settings = self.settings.clone();
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || trigger_pipeline_action(&remote, action, &settings))
                .await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(Ok(msg)) => {
                        view.set_notice(msg, false, cx);
                        view.refresh_active_repo_pipelines(true, cx);
                    }
                    Ok(Err(e)) => {
                        view.set_notice(format!("{e}"), true, cx);
                    }
                    Err(e) => {
                        view.set_notice(format!("Pipeline action failed: {e}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Saves a DPAPI-encrypted GitLab / GitHub Personal Access Token for the detected host and refreshes immediately.
    pub fn save_pipeline_forge_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((host, kind)) = self
            .pipelines_snapshot
            .as_ref()
            .map(|s| (s.remote.host.clone(), s.remote.kind))
            .or_else(|| {
                let rr = self.repos.get(self.selected_repo)?.summary.root.clone();
                tylos_git::detect_git_forge_remote(&rr)
                    .ok()
                    .map(|r| (r.host, r.kind))
            })
        else {
            self.set_notice("No Git remote host detected for this repository", true, cx);
            return;
        };
        let token = self.pipeline_token_input.read(cx).value().trim().to_string();
        if token.is_empty() {
            self.set_notice("Paste a Personal Access Token first", true, cx);
            return;
        }
        let insecure_http = self.pipeline_token_insecure_http;
        if let Err(e) = self
            .settings
            .upsert_git_forge_token(&host, kind, &token, insecure_http)
        {
            self.set_notice(format!("Failed to protect token: {e}"), true, cx);
            return;
        }
        self.sync_shared_settings();
        let s = self.settings.clone();
        self.tokio_rt.spawn_blocking(move || {
            let _ = save_settings(&s);
        });
        self.pipeline_token_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.pipeline_token_panel_open = false;
        self.set_notice(
            format!("Connected {} token for {host} (encrypted with DPAPI)", kind.label()),
            false,
            cx,
        );
        self.refresh_active_repo_pipelines(false, cx);
    }

    /// Fetches the failed job's log (if not already loaded) and launches an AI Agent task to fix it.
    pub fn fix_pipeline_job_with_agent(
        &mut self,
        pipeline: PipelineRun,
        job: PipelineJob,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(remote) = self.pipelines_snapshot.as_ref().map(|s| s.remote.clone()) else {
            return;
        };
        if self.pipelines_selected_job_id == Some(job.id)
            && let Some(ref existing_log) = self.pipelines_job_log
        {
            let prompt = format_failed_job_prompt(&remote, &pipeline, &job, existing_log);
            self.launch_agent_task_from_ide(prompt, false, window, cx);
            return;
        }

        self.set_notice(format!("Fetching log for '{}' to send to Agent...", job.name), false, cx);
        let settings = self.settings.clone();
        let rt = Arc::clone(&self.tokio_rt);
        let job_id = job.id;
        cx.spawn_in(window, async move |this, cx| {
            let log_txt = rt
                .spawn_blocking(move || fetch_pipeline_job_log(&remote, job_id, &settings))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let _ = this.update_in(cx, |view, win, cx| {
                if let Some(ref snap) = view.pipelines_snapshot {
                    let prompt = format_failed_job_prompt(&snap.remote, &pipeline, &job, &log_txt);
                    view.launch_agent_task_from_ide(prompt, false, win, cx);
                }
            });
        })
        .detach();
    }

    // =========================================================================
    // Visual CI/CD Pipelines & Merge Requests Modal (`OverlayMode::GitPipelines`)
    // =========================================================================

    pub fn render_git_pipelines_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (mw, mh) = modal_viewport_size(window, 72.0, 48.0);
        let snap_opt = self.pipelines_snapshot.as_ref();
        let detected_remote = snap_opt.map(|s| s.remote.clone()).or_else(|| {
            let rr = self.repos.get(self.selected_repo)?.summary.root.clone();
            tylos_git::detect_git_forge_remote(&rr).ok()
        });
        let forge_label = detected_remote
            .as_ref()
            .map(|r| r.kind.label())
            .unwrap_or("Git");
        let project_label = detected_remote
            .as_ref()
            .map(|r| r.project_path.clone())
            .unwrap_or_else(|| "No Git Remote".to_string());
        let host_label = detected_remote
            .as_ref()
            .map(|r| r.host.clone())
            .unwrap_or_default();
        let has_saved_token = !host_label.is_empty()
            && self.settings.git_forge_token_for_host(&host_label).is_some();

        let needs_auth = snap_opt.is_some_and(|s| s.needs_auth);
        let show_token_setup = needs_auth || self.pipeline_token_panel_open;

        let active_branch = snap_opt
            .map(|s| s.current_branch.clone())
            .or_else(|| {
                self.repos
                    .get(self.selected_repo)
                    .map(|r| r.summary.branch.clone())
            })
            .unwrap_or_default();

        let branch_only = self.pipelines_branch_only;
        let visible_pipelines: Vec<PipelineRun> = snap_opt
            .map(|s| {
                s.pipelines
                    .iter()
                    .filter(|p| !branch_only || p.git_ref == active_branch)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let selected_pipeline: Option<PipelineRun> = snap_opt.and_then(|s| {
            self.pipelines_selected_id
                .and_then(|id| s.pipelines.iter().find(|p| p.id == id))
                .or_else(|| visible_pipelines.first())
                .or_else(|| s.pipelines.first())
                .cloned()
        });

        let selected_job: Option<PipelineJob> = selected_pipeline.as_ref().and_then(|pipe| {
            let jid = self.pipelines_selected_job_id?;
            pipe.stages
                .iter()
                .flat_map(|st| st.jobs.iter())
                .find(|j| j.id == jid)
                .cloned()
        });

        let open_mrs = snap_opt
            .map(|s| s.merge_requests.clone())
            .unwrap_or_default();
        let primary_mr = snap_opt.and_then(|s| s.current_branch_mr()).cloned();
        let auth_source = snap_opt.and_then(|s| s.auth_source.clone());

        v_flex()
            .id("git-pipelines-modal")
            .w(mw)
            .h(mh)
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
            // 1. Top Header Bar
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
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
                            .flex_1()
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(5.))
                                    .bg(accent_bg())
                                    .text_size(text_badge())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(accent())
                                    .flex_shrink_0()
                                    .child(forge_label),
                            )
                            .child(
                                div()
                                    .text_size(text_heading())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(SharedString::from(project_label.clone())),
                            )
                            .when(!host_label.is_empty(), |r| {
                                r.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_surface())
                                        .text_size(text_badge())
                                        .text_color(text_muted())
                                        .flex_shrink_0()
                                        .child(SharedString::from(host_label.clone())),
                                )
                            })
                            .when_some(auth_source, |r, src| {
                                r.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_surface())
                                        .text_size(text_badge())
                                        .text_color(success())
                                        .flex_shrink_0()
                                        .child(SharedString::from(format!("✓ {src}"))),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .flex_shrink_0()
                            .when(
                                detected_remote
                                    .as_ref()
                                    .is_some_and(|r| r.kind == GitForgeKind::GitLab)
                                    && !active_branch.is_empty()
                                    && !needs_auth,
                                |r| {
                                    let run_branch = active_branch.clone();
                                    let btn_lbl = format!("New Pipeline ({run_branch})");
                                    r.child(
                                        Button::new("pipe-run-new-btn")
                                            .primary()
                                            .small()
                                            .icon(LucideIcon::Play)
                                            .label(SharedString::from(btn_lbl))
                                            .tooltip("Start a new GitLab CI pipeline on the active branch")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.execute_pipeline_action(
                                                    PipelineAction::RunNewPipeline(
                                                        run_branch.clone(),
                                                    ),
                                                    cx,
                                                );
                                            })),
                                    )
                                },
                            )
                            .child(
                                Button::new("pipe-token-toggle-btn")
                                    .small()
                                    .with_variant(if show_token_setup {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .icon(LucideIcon::KeyRound)
                                    .label(if has_saved_token { "Token ✓" } else { "Connect Token" })
                                    .tooltip("Configure encrypted Personal Access Token for this Git server")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pipeline_token_panel_open =
                                            !this.pipeline_token_panel_open;
                                        cx.notify();
                                    })),
                            )
                            .when_some(detected_remote.clone(), |r, rem| {
                                let web_url = rem.pipelines_web_url();
                                r.child(
                                    Button::new("pipe-open-web-btn")
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::ExternalLink)
                                        .label("Open Web")
                                        .on_click(cx.listener(move |_, _, _, _| {
                                            open_url_in_system_browser(&web_url);
                                        })),
                                )
                            })
                            .child(
                                Button::new("pipe-refresh-btn")
                                    .secondary()
                                    .small()
                                    .loading(self.pipelines_loading)
                                    .icon(LucideIcon::RefreshCw)
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_active_repo_pipelines(false, cx);
                                    })),
                            )
                            .child(
                                Button::new("pipe-close-btn")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.overlay = OverlayMode::None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // 2. Friendly 2-Step Guided Token Setup Card (shown when auth needed or toggled)
            .when(show_token_setup, |root| {
                let token_url = detected_remote
                    .as_ref()
                    .map(|r| r.token_setup_url())
                    .unwrap_or_default();
                let auth_msg = snap_opt
                    .and_then(|s| s.auth_hint.clone())
                    .unwrap_or_else(|| {
                        format!(
                            "Connect your {forge_label} account on `{host_label}` to inspect pipelines, live job logs, and control Retry/Cancel directly inside Tylos."
                        )
                    });
                let host_remove = host_label.clone();
                root.child(
                    v_flex()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .bg(bg_surface())
                        .border_b_1()
                        .border_color(accent())
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .gap_0p5()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_primary())
                                                .child(SharedString::from(format!(
                                                    "Quick Connect: {forge_label} ({host_label})"
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_secondary())
                                                .child(SharedString::from(auth_msg)),
                                        ),
                                )
                                .when(!token_url.is_empty(), |r| {
                                    r.child(
                                        Button::new("pipe-open-token-page")
                                            .secondary()
                                            .small()
                                            .icon(LucideIcon::ExternalLink)
                                            .label(SharedString::from(format!(
                                                "1. Create {forge_label} Token"
                                            )))
                                            .tooltip("Opens your Personal Access Token page with scopes pre-filled")
                                            .on_click(cx.listener(move |_, _, _, _| {
                                                open_url_in_system_browser(&token_url);
                                            })),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&self.pipeline_token_input).cleanable(true)),
                                )
                                .child(
                                    Button::new("pipe-token-http-toggle")
                                        .small()
                                        .with_variant(if self.pipeline_token_insecure_http {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Ghost
                                        })
                                        .label(if self.pipeline_token_insecure_http {
                                            "HTTP (LAN)"
                                        } else {
                                            "HTTPS"
                                        })
                                        .tooltip("Switch to HTTP only if your internal GitLab server does not use HTTPS")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pipeline_token_insecure_http =
                                                !this.pipeline_token_insecure_http;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("pipe-token-save-btn")
                                        .primary()
                                        .small()
                                        .icon(LucideIcon::Check)
                                        .label("2. Connect & Load")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_pipeline_forge_token(window, cx);
                                        })),
                                )
                                .when(has_saved_token, |r| {
                                    r.child(
                                        Button::new("pipe-token-remove-btn")
                                            .ghost()
                                            .small()
                                            .label("Disconnect")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.settings.remove_git_forge_token(&host_remove);
                                                this.sync_shared_settings();
                                                let s = this.settings.clone();
                                                this.tokio_rt.spawn_blocking(move || {
                                                    let _ = save_settings(&s);
                                                });
                                                this.set_notice(
                                                    format!("Removed saved token for {host_remove}"),
                                                    false,
                                                    cx,
                                                );
                                                this.refresh_active_repo_pipelines(true, cx);
                                            })),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(text_badge())
                                .text_color(text_muted())
                                .child("Tip: Grant `read_api` to view pipelines & logs, or `api` to also Retry / Cancel / Play jobs. Saved encrypted with Windows DPAPI."),
                        ),
                )
            })
            // 3. Active Merge Request / Pull Request Hero Banner
            .when_some(primary_mr, |root, mr| {
                let mr_prefix = if detected_remote
                    .as_ref()
                    .is_some_and(|r| r.kind == GitForgeKind::GitHub)
                {
                    "#"
                } else {
                    "!"
                };
                let mr_url = mr.web_url.clone();
                let extra_mr_count = open_mrs.len().saturating_sub(1);
                root.child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .bg(bg_surface())
                        .border_b_1()
                        .border_color(border_subtle())
                        .items_center()
                        .justify_between()
                        .gap_3()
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
                                        .rounded(px(99.))
                                        .bg(bg_elevated())
                                        .text_size(text_badge())
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(success())
                                        .flex_shrink_0()
                                        .child(SharedString::from(format!(
                                            "Open {mr_prefix}{}",
                                            mr.iid
                                        ))),
                                )
                                .child(
                                    div()
                                        .text_size(text_body())
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(text_primary())
                                        .truncate()
                                        .child(SharedString::from(mr.title)),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(bg_canvas())
                                        .font_family(mono_font_family())
                                        .text_size(text_badge())
                                        .text_color(accent())
                                        .flex_shrink_0()
                                        .child(SharedString::from(format!(
                                            "{} → {}",
                                            mr.source_branch, mr.target_branch
                                        ))),
                                )
                                .when(mr.auto_merge, |r| {
                                    r.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(accent_bg())
                                            .text_size(text_badge())
                                            .text_color(accent())
                                            .flex_shrink_0()
                                            .child("Auto-merge"),
                                    )
                                })
                                .when(extra_mr_count > 0, |r| {
                                    r.child(
                                        div()
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .flex_shrink_0()
                                            .child(format!("+{extra_mr_count} open")),
                                    )
                                }),
                        )
                        .when(!mr_url.is_empty(), |r| {
                            r.child(
                                Button::new("pipe-open-mr-btn")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::ExternalLink)
                                    .label("Open MR")
                                    .on_click(cx.listener(move |_, _, _, _| {
                                        open_url_in_system_browser(&mr_url);
                                    })),
                            )
                        }),
                )
            })
            // 4. Main Content Area (Error / Loading / Split-Pane Pipelines + Stages + Live Job Log)
            .child(if let Some(ref err_msg) = self.pipelines_error {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .gap_2()
                    .child(
                        Icon::new(LucideIcon::ShieldAlert)
                            .size(px(24.))
                            .text_color(warning()),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(text_primary())
                            .child("Could not load CI/CD Pipelines"),
                    )
                    .child(
                        div()
                            .max_w(px(520.))
                            .text_center()
                            .text_size(text_meta())
                            .text_color(text_secondary())
                            .child(SharedString::from(err_msg.clone())),
                    )
                    .child(
                        Button::new("pipe-err-retry")
                            .primary()
                            .small()
                            .icon(LucideIcon::RefreshCw)
                            .label("Try Again")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_active_repo_pipelines(false, cx);
                            })),
                    )
                    .into_any_element()
            } else if self.pipelines_loading && snap_opt.is_none() {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(Spinner::new().small().color(accent()))
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_secondary())
                            .child("Loading pipelines and merge requests..."),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // Left Pane: Recent Pipelines List
                    .child(
                        v_flex()
                            .w(px(275.))
                            .flex_shrink_0()
                            .h_full()
                            .bg(bg_sidebar())
                            .border_r_1()
                            .border_color(border_subtle())
                            .child(
                                h_flex()
                                    .px_3()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(border_subtle())
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(text_badge())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_muted())
                                            .child(format!(
                                                "PIPELINES ({})",
                                                visible_pipelines.len()
                                            )),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Button::new("pipe-filter-all")
                                                    .small()
                                                    .with_variant(if !branch_only {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Ghost
                                                    })
                                                    .label("All")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pipelines_branch_only = false;
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("pipe-filter-branch")
                                                    .small()
                                                    .with_variant(if branch_only {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Ghost
                                                    })
                                                    .label("Branch")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pipelines_branch_only = true;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("pipe-list-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .p_2()
                                    .child(
                                        v_flex()
                                            .gap_1p5()
                                            .when(visible_pipelines.is_empty(), |c| {
                                                c.child(
                                                    div()
                                                        .p_3()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .child(if needs_auth {
                                                            "Connect a token above to load pipelines."
                                                        } else {
                                                            "No pipelines found for this filter."
                                                        }),
                                                )
                                            })
                                            .children(visible_pipelines.iter().enumerate().map(
                                                |(pix, p)| {
                                                    let is_sel = selected_pipeline
                                                        .as_ref()
                                                        .is_some_and(|sp| sp.id == p.id);
                                                    let pid = p.id;
                                                    let st_col = pipeline_status_color(p.status);
                                                    v_flex()
                                                        .id(("pipe-row", pix))
                                                        .px_2p5()
                                                        .py_2()
                                                        .gap_1()
                                                        .rounded(px(7.))
                                                        .cursor_pointer()
                                                        .bg(if is_sel {
                                                            bg_elevated()
                                                        } else {
                                                            bg_canvas()
                                                        })
                                                        .border_1()
                                                        .border_color(if is_sel {
                                                            accent()
                                                        } else {
                                                            border_subtle()
                                                        })
                                                        .hover(|s| s.bg(bg_elevated()))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.select_pipeline_run(pid, cx);
                                                            },
                                                        ))
                                                        .child(
                                                            h_flex()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_1()
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .child(
                                                                            div()
                                                                                .w(px(8.))
                                                                                .h(px(8.))
                                                                                .rounded(px(99.))
                                                                                .bg(st_col),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .font_family(
                                                                                    mono_font_family(),
                                                                                )
                                                                                .text_size(
                                                                                    text_body(),
                                                                                )
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    text_primary(),
                                                                                )
                                                                                .child(
                                                                                    SharedString::from(
                                                                                        p.display_number(),
                                                                                    ),
                                                                                ),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .px_1p5()
                                                                        .py_0p5()
                                                                        .rounded(px(4.))
                                                                        .bg(bg_surface())
                                                                        .text_size(text_badge())
                                                                        .text_color(st_col)
                                                                        .child(p.status.label()),
                                                                ),
                                                        )
                                                        .when_some(p.commit_title.clone(), |col, title| {
                                                            col.child(
                                                                div()
                                                                    .text_size(text_meta())
                                                                    .text_color(text_primary())
                                                                    .truncate()
                                                                    .child(SharedString::from(title)),
                                                            )
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .min_w_0()
                                                                .child(
                                                                    div()
                                                                        .font_family(
                                                                            mono_font_family(),
                                                                        )
                                                                        .text_size(text_badge())
                                                                        .text_color(if p.is_merge_request_pipeline() {
                                                                            info()
                                                                        } else {
                                                                            accent()
                                                                        })
                                                                        .truncate()
                                                                        .child(SharedString::from(
                                                                            p.display_ref_label(),
                                                                        )),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .font_family(
                                                                            mono_font_family(),
                                                                        )
                                                                        .text_size(text_badge())
                                                                        .text_color(text_muted())
                                                                        .flex_shrink_0()
                                                                        .child(SharedString::from(
                                                                            p.short_sha.clone(),
                                                                        )),
                                                                ),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_1()
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1()
                                                                        .items_center()
                                                                        .children(p.stages.iter().map(|st| {
                                                                            div()
                                                                                .w(px(7.))
                                                                                .h(px(7.))
                                                                                .rounded(px(99.))
                                                                                .bg(pipeline_status_color(
                                                                                    st.aggregate_status(),
                                                                                ))
                                                                        }))
                                                                        .child(
                                                                            div()
                                                                                .text_size(text_badge())
                                                                                .text_color(text_muted())
                                                                                .child(SharedString::from(
                                                                                    format_compact_iso_time(
                                                                                        &p.created_at,
                                                                                    ),
                                                                                )),
                                                                        ),
                                                                )
                                                                .when_some(p.duration_secs, |r, d| {
                                                                    r.child(
                                                                        div()
                                                                            .text_size(text_badge())
                                                                            .text_color(text_muted())
                                                                            .child(SharedString::from(
                                                                                format_pipeline_duration(d),
                                                                            )),
                                                                    )
                                                                }),
                                                        )
                                                },
                                            )),
                                    ),
                            ),
                    )
                    // Right Pane: Visual Stage Graph (top) + Live Job Trace Log (bottom)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(match selected_pipeline {
                                Some(pipe) => self
                                    .render_selected_pipeline_detail(pipe, selected_job, cx)
                                    .into_any_element(),
                                None => v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .p_6()
                                    .text_size(text_body())
                                    .text_color(text_muted())
                                    .child(if needs_auth {
                                        "Connect your GitLab/GitHub Personal Access Token above to view interactive pipeline stages and live logs."
                                    } else {
                                        "Select a pipeline on the left to inspect its stages, jobs, and logs."
                                    })
                                    .into_any_element(),
                            }),
                    )
                    .into_any_element()
            })
    }

    fn render_selected_pipeline_detail(
        &self,
        pipe: PipelineRun,
        selected_job: Option<PipelineJob>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pipe_id = pipe.id;
        let pipe_url = pipe.web_url.clone();
        let st_col = pipeline_status_color(pipe.status);
        let first_failed_job = pipe.failed_jobs().first().copied().cloned();
        let manual_jobs: Vec<PipelineJob> = pipe.manual_jobs().into_iter().take(2).cloned().collect();
        let remote_for_clicks = self.pipelines_snapshot.as_ref().map(|s| s.remote.clone());
        let pipe_for_fix = pipe.clone();

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            // Pipeline Header & Controls
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .bg(bg_surface())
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
                            .child(if pipe.status.is_active() {
                                Spinner::new().small().color(st_col).into_any_element()
                            } else {
                                div()
                                    .w(px(10.))
                                    .h(px(10.))
                                    .rounded(px(99.))
                                    .bg(st_col)
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child(SharedString::from(format!(
                                        "Pipeline {} · {}",
                                        pipe.display_number(),
                                        pipe.status.label()
                                    ))),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(bg_canvas())
                                    .font_family(mono_font_family())
                                    .text_size(text_meta())
                                    .text_color(accent())
                                    .child(SharedString::from(pipe.display_ref_label())),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child(SharedString::from(pipe.short_sha.clone())),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .flex_shrink_0()
                            .children(manual_jobs.into_iter().enumerate().map(|(mix, mjob)| {
                                let mjid = mjob.id;
                                let mlbl = format!("Run: {}", mjob.name);
                                Button::new(("pipe-hdr-manual", mix))
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Play)
                                    .label(SharedString::from(mlbl))
                                    .tooltip("Trigger this manual / deploy job now")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.execute_pipeline_action(
                                            PipelineAction::PlayJob(mjid),
                                            cx,
                                        );
                                    }))
                            }))
                            .when_some(first_failed_job, |r, fjob| {
                                let p_fix = pipe_for_fix.clone();
                                r.child(
                                    Button::new("pipe-fix-failed-ai")
                                        .primary()
                                        .small()
                                        .icon(LucideIcon::Sparkles)
                                        .label("Fix Failed with AI")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.fix_pipeline_job_with_agent(
                                                p_fix.clone(),
                                                fjob.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(pipe.status.is_active(), |r| {
                                r.child(
                                    Button::new("pipe-cancel-btn")
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::X)
                                        .label("Cancel")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.execute_pipeline_action(
                                                PipelineAction::CancelPipeline(pipe_id),
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(
                                Button::new("pipe-retry-btn")
                                    .secondary()
                                    .small()
                                    .icon(LucideIcon::RotateCcw)
                                    .label("Retry")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.execute_pipeline_action(
                                            PipelineAction::RetryPipeline(pipe_id),
                                            cx,
                                        );
                                    })),
                            )
                            .when(!pipe_url.is_empty(), |r| {
                                r.child(
                                    Button::new("pipe-open-single-web")
                                        .ghost()
                                        .small()
                                        .icon(LucideIcon::ExternalLink)
                                        .tooltip("Open this pipeline in browser")
                                        .on_click(cx.listener(move |_, _, _, _| {
                                            open_url_in_system_browser(&pipe_url);
                                        })),
                                )
                            }),
                    ),
            )
            // Visual Horizontal Stages -> Jobs Graph
            .child(
                div()
                    .id("pipe-stages-scroll")
                    .w_full()
                    .h(px(210.))
                    .flex_shrink_0()
                    .overflow_scroll()
                    .bg(bg_canvas())
                    .border_b_1()
                    .border_color(border_subtle())
                    .p_3()
                    .child(if self.pipelines_stages_loading {
                        h_flex()
                            .gap_2()
                            .items_center()
                            .p_3()
                            .child(Spinner::new().small().color(accent()))
                            .child("Loading stages & jobs...")
                            .into_any_element()
                    } else if pipe.stages.is_empty() {
                        div()
                            .p_3()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child("No jobs reported for this pipeline yet.")
                            .into_any_element()
                    } else {
                        h_flex()
                            .items_start()
                            .gap_2()
                            .children(pipe.stages.iter().enumerate().map(|(six, stage)| {
                                let st_status = stage.aggregate_status();
                                let stage_col = pipeline_status_color(st_status);
                                h_flex()
                                    .items_start()
                                    .gap_2()
                                    .when(six > 0, |r| {
                                        r.child(
                                            div()
                                                .pt_3()
                                                .text_size(text_body())
                                                .text_color(border_strong())
                                                .child("→"),
                                        )
                                    })
                                    .child(
                                        v_flex()
                                            .w(px(215.))
                                            .flex_shrink_0()
                                            .p_2()
                                            .gap_1p5()
                                            .rounded(px(8.))
                                            .bg(bg_surface())
                                            .border_1()
                                            .border_color(border_subtle())
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .pb_1()
                                                    .border_b_1()
                                                    .border_color(border_subtle())
                                                    .child(
                                                        h_flex()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .w(px(7.))
                                                                    .h(px(7.))
                                                                    .rounded(px(99.))
                                                                    .bg(stage_col),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(text_meta())
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(text_primary())
                                                                    .child(SharedString::from(
                                                                        stage.name.clone(),
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_badge())
                                                            .text_color(text_muted())
                                                            .child(format!("{}", stage.jobs.len())),
                                                    ),
                                            )
                                            .children(stage.jobs.iter().enumerate().map(|(jix, job)| {
                                                let j_sel = self.pipelines_selected_job_id
                                                    == Some(job.id);
                                                let j_is_warn =
                                                    job.status.is_failed() && job.allow_failure;
                                                let j_col = if j_is_warn {
                                                    warning()
                                                } else {
                                                    pipeline_status_color(job.status)
                                                };
                                                let jid = job.id;
                                                let rem_click = remote_for_clicks.clone();
                                                let job_for_ai = job.clone();
                                                let pipe_for_ai = pipe.clone();
                                                h_flex()
                                                    .id((
                                                        SharedString::from(format!(
                                                            "pipe-job-{six}"
                                                        )),
                                                        jix,
                                                    ))
                                                    .px_2()
                                                    .py_1p5()
                                                    .rounded(px(6.))
                                                    .gap_1p5()
                                                    .items_center()
                                                    .justify_between()
                                                    .cursor_pointer()
                                                    .bg(if j_sel {
                                                        bg_elevated()
                                                    } else {
                                                        bg_canvas()
                                                    })
                                                    .border_1()
                                                    .border_color(if j_sel {
                                                        accent()
                                                    } else if j_is_warn {
                                                        warning()
                                                    } else if job.status.is_failed() {
                                                        danger()
                                                    } else {
                                                        border_subtle()
                                                    })
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if let Some(ref rem) = rem_click {
                                                                this.load_pipeline_job_log_for(
                                                                    rem.clone(),
                                                                    jid,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    ))
                                                    .child(
                                                        h_flex()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .child(if job.status.is_active() {
                                                                Spinner::new()
                                                                    .small()
                                                                    .color(j_col)
                                                                    .into_any_element()
                                                            } else {
                                                                div()
                                                                    .w(px(7.))
                                                                    .h(px(7.))
                                                                    .rounded(px(99.))
                                                                    .flex_shrink_0()
                                                                    .bg(j_col)
                                                                    .into_any_element()
                                                            })
                                                            .child(
                                                                v_flex()
                                                                    .min_w_0()
                                                                    .flex_1()
                                                                    .child(
                                                                        div()
                                                                            .text_size(text_meta())
                                                                            .font_weight(
                                                                                gpui_kit::FontWeight::MEDIUM,
                                                                            )
                                                                            .text_color(
                                                                                text_primary(),
                                                                            )
                                                                            .truncate()
                                                                            .child(
                                                                                SharedString::from(
                                                                                    job.name.clone(),
                                                                                ),
                                                                            ),
                                                                    )
                                                                    .when(j_is_warn, |c| {
                                                                        c.child(
                                                                            div()
                                                                                .text_size(text_badge())
                                                                                .text_color(warning())
                                                                                .child("Warning (allowed)"),
                                                                        )
                                                                    })
                                                                    .when_some(
                                                                        job.duration_secs,
                                                                        |c, d| {
                                                                            c.child(
                                                                                div()
                                                                                    .text_size(
                                                                                        text_badge(),
                                                                                    )
                                                                                    .text_color(
                                                                                        text_muted(),
                                                                                    )
                                                                                    .child(
                                                                                        SharedString::from(
                                                                                            format_pipeline_duration(d),
                                                                                        ),
                                                                                    ),
                                                                            )
                                                                        },
                                                                    ),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_0p5()
                                                            .flex_shrink_0()
                                                            .when(job.can_play, |r| {
                                                                r.child(
                                                                    Button::new((
                                                                        SharedString::from(
                                                                            format!(
                                                                                "j-play-{six}"
                                                                            ),
                                                                        ),
                                                                        jix,
                                                                    ))
                                                                    .primary()
                                                                    .small()
                                                                    .icon(LucideIcon::Play)
                                                                    .label("Run")
                                                                    .tooltip("Trigger manual / deploy job")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.execute_pipeline_action(
                                                                                PipelineAction::PlayJob(jid),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                            })
                                                            .when(job.can_retry, |r| {
                                                                r.child(
                                                                    Button::new((
                                                                        SharedString::from(
                                                                            format!(
                                                                                "j-retry-{six}"
                                                                            ),
                                                                        ),
                                                                        jix,
                                                                    ))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(LucideIcon::RotateCcw)
                                                                    .tooltip("Retry job")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.execute_pipeline_action(
                                                                                PipelineAction::RetryJob(jid),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                            })
                                                            .when(job.can_cancel, |r| {
                                                                r.child(
                                                                    Button::new((
                                                                        SharedString::from(
                                                                            format!(
                                                                                "j-cancel-{six}"
                                                                            ),
                                                                        ),
                                                                        jix,
                                                                    ))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(LucideIcon::X)
                                                                    .tooltip("Cancel job")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            cx.stop_propagation();
                                                                            this.execute_pipeline_action(
                                                                                PipelineAction::CancelJob(jid),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                            })
                                                            .when(job.status.is_failed(), |r| {
                                                                r.child(
                                                                    Button::new((
                                                                        SharedString::from(
                                                                            format!(
                                                                                "j-ai-{six}"
                                                                            ),
                                                                        ),
                                                                        jix,
                                                                    ))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(LucideIcon::Sparkles)
                                                                    .tooltip("Fix failed job with AI Agent")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            cx.stop_propagation();
                                                                            this.fix_pipeline_job_with_agent(
                                                                                pipe_for_ai.clone(),
                                                                                job_for_ai.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                            }),
                                                    )
                                            })),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
            // Bottom Pane: Color-Coded Live Job Trace Log Viewer
            .child(self.render_pipeline_job_log_pane(pipe, selected_job, cx))
    }

    fn render_pipeline_job_log_pane(
        &self,
        pipe: PipelineRun,
        selected_job: Option<PipelineJob>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let errors_only = self.pipelines_log_errors_only;
        let raw_log = self.pipelines_job_log.as_deref().unwrap_or("");
        let all_lines: Vec<(usize, &str)> = raw_log.lines().enumerate().collect();
        let total_lines = all_lines.len();
        let display_lines: Vec<(usize, String, bool, bool)> = if errors_only {
            all_lines
                .into_iter()
                .filter_map(|(ix, line)| {
                    let lower = line.to_ascii_lowercase();
                    let is_err = is_error_log_line(&lower);
                    let is_warn = is_warning_log_line(&lower);
                    if is_err || is_warn {
                        Some((ix + 1, line.to_string(), is_err, is_warn))
                    } else {
                        None
                    }
                })
                .take(300)
                .collect()
        } else {
            let skip = total_lines.saturating_sub(350);
            all_lines
                .into_iter()
                .skip(skip)
                .map(|(ix, line)| {
                    let lower = line.to_ascii_lowercase();
                    (
                        ix + 1,
                        line.to_string(),
                        is_error_log_line(&lower),
                        is_warning_log_line(&lower),
                    )
                })
                .collect()
        };

        let remote_reload = self.pipelines_snapshot.as_ref().map(|s| s.remote.clone());
        let copy_log = self.pipelines_job_log.clone();

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(bg_canvas())
            .child(
                h_flex()
                    .px_3p5()
                    .py_1p5()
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
                                Icon::new(LucideIcon::Terminal)
                                    .size(icon_sm())
                                    .text_color(text_muted()),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(SharedString::from(match &selected_job {
                                        Some(j) => format!(
                                            "Job Log · {} ({}) — {} lines",
                                            j.name, j.stage, total_lines
                                        ),
                                        None => "Job Log (click any job card above)".to_string(),
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                Button::new("pipe-log-errors-toggle")
                                    .small()
                                    .with_variant(if errors_only {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Ghost
                                    })
                                    .label(if errors_only {
                                        "Errors Only"
                                    } else {
                                        "Filter Errors"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pipelines_log_errors_only =
                                            !this.pipelines_log_errors_only;
                                        cx.notify();
                                    })),
                            )
                            .when_some(selected_job.clone(), |r, job| {
                                let jid = job.id;
                                let jurl = job.web_url.clone();
                                let rem = remote_reload.clone();
                                let job_ai = job.clone();
                                let pipe_ai = pipe.clone();
                                r.child(
                                    Button::new("pipe-log-reload")
                                        .ghost()
                                        .small()
                                        .disabled(self.pipelines_job_log_loading)
                                        .icon(LucideIcon::RefreshCw)
                                        .tooltip("Reload job log")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(ref r2) = rem {
                                                this.load_pipeline_job_log_for(r2.clone(), jid, cx);
                                            }
                                        })),
                                )
                                .when_some(copy_log.clone(), |r2, txt| {
                                    r2.child(
                                        Button::new("pipe-log-copy")
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::Copy)
                                            .label("Copy")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    txt.clone(),
                                                ));
                                                this.set_notice("Copied job log", false, cx);
                                            })),
                                    )
                                })
                                .when(job.status.is_failed(), |r2| {
                                    r2.child(
                                        Button::new("pipe-log-fix-ai")
                                            .primary()
                                            .small()
                                            .icon(LucideIcon::Sparkles)
                                            .label("Fix with AI")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.fix_pipeline_job_with_agent(
                                                    pipe_ai.clone(),
                                                    job_ai.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .when(!jurl.is_empty(), |r2| {
                                    r2.child(
                                        Button::new("pipe-log-open-web")
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::ExternalLink)
                                            .tooltip("Open job on web")
                                            .on_click(cx.listener(move |_, _, _, _| {
                                                open_url_in_system_browser(&jurl);
                                            })),
                                    )
                                })
                            }),
                    ),
            )
            .child(
                div()
                    .id("pipe-job-log-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_scroll()
                    .p_3()
                    .child(if self.pipelines_job_log_loading {
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Spinner::new().small().color(accent()))
                            .child("Loading live job trace...")
                            .into_any_element()
                    } else if selected_job.is_none() {
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child("Click any job card in the stage graph above to inspect its full trace log.")
                            .into_any_element()
                    } else if display_lines.is_empty() {
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child(if errors_only {
                                "No error or warning lines matched in this job log. Switch off 'Errors Only' to view full output."
                            } else {
                                "Job trace is empty."
                            })
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap(px(1.))
                            .font_family(mono_font_family())
                            .text_size(text_meta())
                            .children(display_lines.into_iter().map(
                                |(line_no, text, is_err, is_warn)| {
                                    let is_cmd = text.trim_start().starts_with("$ ");
                                    let fg = if is_err {
                                        danger()
                                    } else if is_warn {
                                        warning()
                                    } else if is_cmd {
                                        accent()
                                    } else {
                                        text_secondary()
                                    };
                                    h_flex()
                                        .gap_2p5()
                                        .items_start()
                                        .when(is_err, |row| row.bg(bg_surface()).rounded(px(3.)))
                                        .child(
                                            div()
                                                .w(px(44.))
                                                .flex_shrink_0()
                                                .text_right()
                                                .text_color(text_muted())
                                                .child(line_no.to_string()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_color(fg)
                                                .child(SharedString::from(text)),
                                        )
                                },
                            ))
                            .into_any_element()
                    }),
            )
    }
}
