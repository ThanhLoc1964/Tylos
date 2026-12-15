//! Orca-inspired power-user modals & viewers for Tylos:
//! - Universal Jump Palette (`Ctrl+Alt+J`): Tasks, Dev Ports, GitHub Issues, and Open Tabs
//! - Resource Manager, Workspace Cleanup & Sparse Checkout Presets (`Ctrl+Alt+M`)
//! - Floating Mini Agent Dashboard (`Ctrl+Alt+D`): 3-column live multi-agent board
//! - Native RFC-4180 CSV/TSV Table Viewer with pagination & click-to-copy cells
//! - Contextual Feature Tips & reactive Coding Pet status bar helper.

use crate::agent_inbox::InboxBucket;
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
    AnyElement, ClipboardItem, Context, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use std::path::PathBuf;
use std::sync::Arc;
use tylos_agent::{collect_resource_snapshot, terminate_process_pid};
use tylos_git::{
    apply_sparse_checkout, list_github_issues, prune_worktrees, remove_worktree,
    scan_worktree_cleanup_candidates,
};
use tylos_workspace::{SparseCheckoutPreset, save_settings};

/// Contextual feature tips displayed subtly in the status bar (one at a time, dismissible).
pub const CONTEXTUAL_FEATURE_TIPS: &[(&str, &str)] = &[
    (
        "jump_palette",
        "Tip: Press Ctrl+Alt+J for Universal Jump (Tasks, Ports, Issues, Tabs)",
    ),
    (
        "side_chat",
        "Tip: Use /side in Agent Chat to ask side questions without polluting context",
    ),
    (
        "resource_mgr",
        "Tip: Press Ctrl+Alt+M to inspect dev ports, RAM, and clean merged worktrees",
    ),
    (
        "mini_dashboard",
        "Tip: Press Ctrl+Alt+D for the 3-column Floating Mini Agent Dashboard",
    ),
    (
        "fts_history",
        "Tip: Open History (Ctrl+Alt+H) -> FTS5 mode to search inside all past agent chats",
    ),
];

/// Opens an `http://` or `https://` URL in the OS default browser without spawning a console window.
pub fn open_url_in_system_browser(url: &str) {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(trimmed).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
    }
}

/// Human-readable byte size formatter (e.g. `142.6 MB`).
pub fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// RFC-4180 CSV / TSV parser supporting quoted fields, escaped `""`, CRLF/LF, and embedded newlines.
pub fn parse_csv_rows(input: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            row.push(std::mem::take(&mut field));
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            if !(row.len() == 1 && row[0].is_empty() && chars.peek().is_none()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else if ch == '\n' {
            row.push(std::mem::take(&mut field));
            if !(row.len() == 1 && row[0].is_empty() && chars.peek().is_none()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else {
            field.push(ch);
        }
    }

    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }

    rows
}

impl TylosAppView {
    /// Returns the first non-dismissed contextual tip for the status bar, if any.
    pub fn active_contextual_tip(&self) -> Option<(&'static str, &'static str)> {
        let len = CONTEXTUAL_FEATURE_TIPS.len();
        if len == 0 {
            return None;
        }
        for offset in 0..len {
            let ix = (self.active_feature_tip_index + offset) % len;
            let (id, msg) = CONTEXTUAL_FEATURE_TIPS[ix];
            if !self.settings.dismissed_feature_tips.iter().any(|d| d == id) {
                return Some((id, msg));
            }
        }
        None
    }

    /// Dismisses a contextual feature tip permanently into `settings.toml`.
    pub fn dismiss_feature_tip(&mut self, tip_id: &str, cx: &mut Context<Self>) {
        if !self
            .settings
            .dismissed_feature_tips
            .iter()
            .any(|d| d == tip_id)
        {
            self.settings.dismissed_feature_tips.push(tip_id.to_string());
            self.active_feature_tip_index =
                (self.active_feature_tip_index + 1) % CONTEXTUAL_FEATURE_TIPS.len().max(1);
            self.sync_shared_settings();
            let s = self.settings.clone();
            self.tokio_rt.spawn_blocking(move || {
                let _ = save_settings(&s);
            });
            cx.notify();
        }
    }

    /// Returns a lightweight animated face & tooltip for the optional Status Bar Coding Pet.
    pub fn coding_pet_face(&self) -> (&'static str, &'static str) {
        if self.agent_attention_count > 0 {
            if self.coding_pet_tick % 2 == 0 {
                ("(=^･o･^=)?", "Coding Pet: An agent needs your review or approval!")
            } else {
                ("(=^･ω･^=)!", "Coding Pet: Click to open Floating Agent Dashboard")
            }
        } else if self.agent_running_count > 0 {
            match self.coding_pet_tick % 4 {
                0 => ("(=^･ω･^=)✎", "Coding Pet: Agents are actively coding..."),
                1 => ("(=^･-･^=)⌨", "Coding Pet: Agents are actively coding..."),
                2 => ("(=^･ω･^=)⚡", "Coding Pet: Agents are actively coding..."),
                _ => ("(=^･▽･^=)✎", "Coding Pet: Agents are actively coding..."),
            }
        } else if self.resource_snapshot.disk_low_warning {
            ("(°△°;)!", "Coding Pet: Low disk space detected! Click to inspect.")
        } else {
            ("(∪｡∪)zzZ", "Coding Pet: All quiet — click to open Floating Agent Dashboard")
        }
    }

    /// Triggers a lightweight background snapshot of host RAM, disk, listening dev ports, and agent/dev processes.
    pub fn refresh_resource_snapshot(&mut self, silent: bool, cx: &mut Context<Self>) {
        if self.resource_loading {
            return;
        }
        self.resource_loading = true;
        if !silent {
            cx.notify();
        }

        let probe_path = self
            .workspace
            .as_ref()
            .and_then(|w| w.roots.first().map(|r| r.path.clone()))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let rt = Arc::clone(&self.tokio_rt);

        cx.spawn(async move |this, cx| {
            let snap = rt
                .spawn_blocking(move || collect_resource_snapshot(Some(&probe_path)))
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                let ports = snap.ports.clone();
                view.resource_snapshot = snap;
                view.resource_loading = false;
                view.agent_hub.update(cx, |hub, cx| {
                    hub.set_listening_ports(ports, cx);
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads open GitHub issues for the active Git repository (via `gh issue list`).
    /// When `silent` is true (e.g. background load inside Universal Jump Palette), auth/CLI errors
    /// are kept inline inside the Issues tab instead of popping a red toast.
    pub fn refresh_github_issues(&mut self, silent: bool, cx: &mut Context<Self>) {
        let Some(repo_root) = self
            .repos
            .get(self.selected_repo)
            .map(|r| r.summary.root.clone())
        else {
            return;
        };
        if self.github_issues_loading {
            return;
        }
        self.github_issues_loading = true;
        if !silent {
            self.github_issues_error = None;
        }
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || list_github_issues(&repo_root, 25))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.github_issues_loading = false;
                match res {
                    Ok(Ok(items)) => {
                        view.github_issues = items;
                        view.github_issues_error = None;
                    }
                    Ok(Err(err)) => {
                        let raw = err.to_string();
                        let friendly = if raw.contains("gh auth login") || raw.contains("GH_TOKEN") {
                            "GitHub CLI not signed in — run `gh auth login` in terminal to browse GitHub Issues."
                                .to_string()
                        } else {
                            raw.replace('\r', " ")
                                .replace('\n', " ")
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                        };
                        view.github_issues_error = Some(friendly.clone());
                        if !silent {
                            view.set_notice(format!("GitHub Issues: {friendly}"), true, cx);
                        }
                    }
                    Err(err) => {
                        let friendly = format!("GitHub Issues task failed: {err}");
                        view.github_issues_error = Some(friendly.clone());
                        if !silent {
                            view.set_notice(friendly, true, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Scans all Git worktrees of the selected repo for disk usage & cleanup eligibility.
    pub fn refresh_cleanup_candidates(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repos.get(self.selected_repo) else {
            self.cleanup_candidates.clear();
            return;
        };
        if self.cleanup_loading {
            return;
        }
        let repo_root = repo.summary.root.clone();
        let base_branch = Some(repo.summary.branch.clone());
        self.cleanup_loading = true;
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    scan_worktree_cleanup_candidates(&repo_root, base_branch.as_deref())
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.cleanup_loading = false;
                match res {
                    Ok(Ok(items)) => {
                        view.cleanup_candidates = items;
                    }
                    Ok(Err(err)) => {
                        view.set_notice(format!("Worktree scan failed: {err}"), true, cx);
                    }
                    Err(err) => {
                        view.set_notice(format!("Worktree scan task failed: {err}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the Universal Jump Palette (`Ctrl+Alt+J`).
    pub fn open_jump_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = OverlayMode::JumpPalette;
        self.overlay_selected_index = 0;
        self.jump_palette_query.clear();
        self.jump_palette_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        self.refresh_resource_snapshot(true, cx);
        if self.github_issues.is_empty() && !self.repos.is_empty() {
            self.refresh_github_issues(true, cx);
        }
        cx.notify();
    }

    /// Opens the Resource Manager, Workspace Cleanup & Sparse Presets modal (`Ctrl+Alt+M`).
    pub fn open_resource_manager_modal(
        &mut self,
        initial_tab: u8,
        cx: &mut Context<Self>,
    ) {
        self.overlay = OverlayMode::ResourceManager;
        self.resource_tab = initial_tab.min(2);
        self.refresh_resource_snapshot(false, cx);
        if self.resource_tab == 1 || self.cleanup_candidates.is_empty() {
            self.refresh_cleanup_candidates(cx);
        }
        cx.notify();
    }

    /// Toggles the Floating Mini Agent Dashboard (`Ctrl+Alt+D`).
    pub fn toggle_floating_dashboard(&mut self, cx: &mut Context<Self>) {
        if self.overlay == OverlayMode::FloatingDashboard {
            self.overlay = OverlayMode::None;
        } else {
            self.overlay = OverlayMode::FloatingDashboard;
            self.refresh_resource_snapshot(true, cx);
        }
        cx.notify();
    }

    /// Switches into Agent Hub mode and selects a task by `(project_id, task_id)`.
    pub fn jump_to_agent_task(
        &mut self,
        project_id: String,
        task_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay = OverlayMode::None;
        if !self.dual_mode.agent_hub_active {
            self.dual_mode.agent_hub_active = true;
            self.settings.workspace_mode_agent_hub = true;
            let s = self.settings.clone();
            self.tokio_rt.spawn_blocking(move || {
                let _ = save_settings(&s);
            });
        }
        self.agent_hub.update(cx, |hub, cx| {
            hub.select_task_by_id(project_id, task_id, window, cx);
        });
        cx.notify();
    }

    /// Switches into Agent Hub and launches a new worktree task with the given prompt (e.g. from a GitHub Issue or CI failure).
    pub fn launch_agent_task_from_ide(
        &mut self,
        prompt: String,
        use_worktree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay = OverlayMode::None;
        if !self.dual_mode.agent_hub_active {
            self.dual_mode.agent_hub_active = true;
            self.settings.workspace_mode_agent_hub = true;
            let s = self.settings.clone();
            self.tokio_rt.spawn_blocking(move || {
                let _ = save_settings(&s);
            });
        }
        self.agent_hub.update(cx, |hub, cx| {
            hub.launch_task_from_prompt(prompt, use_worktree, window, cx);
        });
        cx.notify();
    }

    // =========================================================================
    // 1. Universal Jump Palette (`OverlayMode::JumpPalette`, `Ctrl+Alt+J`)
    // =========================================================================

    pub fn render_jump_palette_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (mw, mh) = modal_viewport_size(window, 48.0, 38.0);
        let q = self.jump_palette_query.trim().to_ascii_lowercase();
        let filter = self.jump_palette_filter;

        let all_tasks = self.agent_hub.read(cx).snapshot_inbox_items();
        let filtered_tasks: Vec<_> = if filter == 0 || filter == 1 {
            all_tasks
                .into_iter()
                .filter(|t| {
                    q.is_empty()
                        || t.title.to_ascii_lowercase().contains(&q)
                        || t.project_name.to_ascii_lowercase().contains(&q)
                        || t.branch_label.to_ascii_lowercase().contains(&q)
                })
                .take(12)
                .collect()
        } else {
            Vec::new()
        };

        let filtered_ports: Vec<_> = if filter == 0 || filter == 2 {
            self.resource_snapshot
                .ports
                .iter()
                .filter(|p| {
                    q.is_empty()
                        || p.port.to_string().contains(&q)
                        || p.process_name.to_ascii_lowercase().contains(&q)
                        || p.command_line.to_ascii_lowercase().contains(&q)
                })
                .take(10)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let filtered_issues: Vec<_> = if filter == 0 || filter == 3 {
            self.github_issues
                .iter()
                .filter(|iss| {
                    q.is_empty()
                        || iss.title.to_ascii_lowercase().contains(&q)
                        || format!("#{}", iss.number).contains(&q)
                        || iss
                            .labels
                            .iter()
                            .any(|l| l.to_ascii_lowercase().contains(&q))
                })
                .take(10)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let filtered_tabs: Vec<(usize, String, String)> = if filter == 0 || filter == 4 {
            self.tabs
                .iter()
                .enumerate()
                .filter_map(|(ix, t)| {
                    let title = t.title().to_string();
                    let sub = t
                        .path()
                        .map(|p| self.compute_relative_path(p))
                        .unwrap_or_default();
                    if q.is_empty()
                        || title.to_ascii_lowercase().contains(&q)
                        || sub.to_ascii_lowercase().contains(&q)
                    {
                        Some((ix, title, sub))
                    } else {
                        None
                    }
                })
                .take(10)
                .collect()
        } else {
            Vec::new()
        };

        let issues_empty = filtered_issues.is_empty();
        let empty_all = filtered_tasks.is_empty()
            && filtered_ports.is_empty()
            && issues_empty
            && filtered_tabs.is_empty();

        let chips: &[(u8, &str)] = &[
            (0, "All"),
            (1, "Agent Tasks"),
            (2, "Dev Ports"),
            (3, "GitHub Issues"),
            (4, "Open Tabs"),
        ];

        v_flex()
            .w(mw)
            .max_h(mh)
            .rounded(px(10.))
            .bg(bg_surface())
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
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(Icon::new(LucideIcon::Search).size(icon_sm()).text_color(accent()))
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child("UNIVERSAL JUMP PALETTE (Ctrl+Alt+J)"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Button::new("jump-refresh-all")
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::RefreshCw)
                                            .tooltip("Refresh Ports & GitHub Issues")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_resource_snapshot(false, cx);
                                                this.refresh_github_issues(false, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("jump-close-btn")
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
                    .child(Input::new(&self.jump_palette_input).cleanable(true))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .flex_wrap()
                            .children(chips.iter().map(|&(idx, label)| {
                                let active = filter == idx;
                                Button::new(("jump-chip", idx as usize))
                                    .small()
                                    .with_variant(if active {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.jump_palette_filter = idx;
                                        cx.notify();
                                    }))
                            })),
                    ),
            )
            .child(
                div()
                    .id("jump-palette-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_2()
                    .child(
                        v_flex()
                            .gap_3()
                            .when(!filtered_tasks.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .px_2()
                                                .text_size(text_badge())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child(format!("AGENT TASKS ({})", filtered_tasks.len())),
                                        )
                                        .children(filtered_tasks.into_iter().enumerate().map(|(ix, item)| {
                                            let pid = item.project_id.clone();
                                            let tid = item.task_id.clone();
                                            let bucket = item.bucket();
                                            let status_color = match bucket {
                                                InboxBucket::NeedsAttention => warning(),
                                                InboxBucket::Running => accent(),
                                                InboxBucket::ReadyForReview => success(),
                                                InboxBucket::FailedOrExited => danger(),
                                            };
                                            h_flex()
                                                .id(("jump-task", ix))
                                                .px_2p5()
                                                .py_1p5()
                                                .rounded(px(6.))
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_elevated()))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.jump_to_agent_task(
                                                        pid.clone(),
                                                        tid.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }))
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
                                                                .bg(status_color),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .text_color(text_primary())
                                                                .truncate()
                                                                .child(SharedString::from(item.title)),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .flex_shrink_0()
                                                        .children(item.active_ports.iter().take(2).map(|p| {
                                                            div()
                                                                .px_1p5()
                                                                .rounded(px(4.))
                                                                .bg(bg_elevated())
                                                                .text_size(text_badge())
                                                                .text_color(success())
                                                                .child(format!(":{p}"))
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .text_color(text_muted())
                                                                .child(SharedString::from(format!(
                                                                    "{} · {}",
                                                                    item.project_name, item.branch_label
                                                                ))),
                                                        ),
                                                )
                                        })),
                                )
                            })
                            .when(!filtered_ports.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .px_2()
                                                .text_size(text_badge())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child(format!("LISTENING DEV PORTS ({})", filtered_ports.len())),
                                        )
                                        .children(filtered_ports.into_iter().enumerate().map(|(ix, p)| {
                                            let open_url = p.url.clone();
                                            let pid = p.pid;
                                            let port_num = p.port;
                                            h_flex()
                                                .id(("jump-port", ix))
                                                .px_2p5()
                                                .py_1p5()
                                                .rounded(px(6.))
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_elevated()))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    open_url_in_system_browser(&open_url);
                                                    this.overlay = OverlayMode::None;
                                                    cx.notify();
                                                }))
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .child(
                                                            div()
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded(px(4.))
                                                                .bg(accent_bg())
                                                                .font_family(mono_font_family())
                                                                .text_size(text_badge())
                                                                .font_weight(gpui_kit::FontWeight::BOLD)
                                                                .text_color(success())
                                                                .child(format!(":{port_num}")),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .text_color(text_primary())
                                                                .truncate()
                                                                .child(SharedString::from(format!(
                                                                    "{} (PID {} · {} MB)",
                                                                    p.process_name, p.pid, p.memory_mb
                                                                ))),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .flex_shrink_0()
                                                        .child(
                                                            Button::new(("jump-port-open", ix))
                                                                .ghost()
                                                                .small()
                                                                .icon(LucideIcon::ExternalLink)
                                                                .label("Open")
                                                                .on_click(cx.listener({
                                                                    let u = p.url.clone();
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        open_url_in_system_browser(&u);
                                                                        this.overlay = OverlayMode::None;
                                                                        cx.notify();
                                                                    }
                                                                })),
                                                        )
                                                        .child(
                                                            Button::new(("jump-port-kill", ix))
                                                                .ghost()
                                                                .small()
                                                                .icon(LucideIcon::X)
                                                                .tooltip("Terminate process")
                                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    match terminate_process_pid(pid) {
                                                                        Ok(()) => {
                                                                            this.set_notice(
                                                                                format!("Stopped port :{port_num} (PID {pid})"),
                                                                                false,
                                                                                cx,
                                                                            );
                                                                            this.refresh_resource_snapshot(false, cx);
                                                                        }
                                                                        Err(e) => {
                                                                            this.set_notice(format!("{e}"), true, cx);
                                                                        }
                                                                    }
                                                                })),
                                                        ),
                                                )
                                        })),
                                )
                            })
                            .when(!filtered_issues.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .px_2()
                                                .text_size(text_badge())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child(format!("GITHUB ISSUES ({})", filtered_issues.len())),
                                        )
                                        .children(filtered_issues.into_iter().enumerate().map(|(ix, iss)| {
                                            let prompt = format!(
                                                "Fix GitHub Issue #{}: {}\n\nIssue URL: {}\n\nDetails:\n{}",
                                                iss.number, iss.title, iss.url, iss.body_preview
                                            );
                                            let url = iss.url.clone();
                                            h_flex()
                                                .id(("jump-issue", ix))
                                                .px_2p5()
                                                .py_1p5()
                                                .rounded(px(6.))
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_elevated()))
                                                .on_click(cx.listener({
                                                    let p = prompt.clone();
                                                    move |this, _, window, cx| {
                                                        this.launch_agent_task_from_ide(
                                                            p.clone(),
                                                            true,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                }))
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .child(
                                                            div()
                                                                .text_size(text_meta())
                                                                .font_family(mono_font_family())
                                                                .text_color(accent())
                                                                .flex_shrink_0()
                                                                .child(format!("#{}", iss.number)),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .text_color(text_primary())
                                                                .truncate()
                                                                .child(SharedString::from(iss.title)),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .flex_shrink_0()
                                                        .child(
                                                            Button::new(("jump-issue-start", ix))
                                                                .primary()
                                                                .small()
                                                                .icon(LucideIcon::Play)
                                                                .label("Start Task")
                                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.launch_agent_task_from_ide(
                                                                        prompt.clone(),
                                                                        true,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                })),
                                                        )
                                                        .when(!url.is_empty(), |r| {
                                                            r.child(
                                                                Button::new(("jump-issue-open", ix))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(LucideIcon::ExternalLink)
                                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        open_url_in_system_browser(&url);
                                                                    })),
                                                            )
                                                        }),
                                                )
                                        })),
                                )
                            })
                            .when(!filtered_tabs.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .px_2()
                                                .text_size(text_badge())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child(format!("OPEN TABS ({})", filtered_tabs.len())),
                                        )
                                        .children(filtered_tabs.into_iter().map(|(ix, title, sub)| {
                                            h_flex()
                                                .id(("jump-tab", ix))
                                                .px_2p5()
                                                .py_1p5()
                                                .rounded(px(6.))
                                                .gap_2()
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(bg_elevated()))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.overlay = OverlayMode::None;
                                                    this.exit_agent_hub_to_ide();
                                                    this.active_tab = Some(ix);
                                                    this.active_pane = crate::state::EditorPane::Primary;
                                                    cx.notify();
                                                }))
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(Icon::new(LucideIcon::FileText).size(icon_xs()).text_color(text_muted()))
                                                        .child(
                                                            div()
                                                                .text_size(text_body())
                                                                .text_color(text_primary())
                                                                .child(SharedString::from(title)),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_meta())
                                                        .text_color(text_muted())
                                                        .truncate()
                                                        .child(SharedString::from(sub)),
                                                )
                                        })),
                                )
                            })
                            .when(filter == 3 && issues_empty, |col| {
                                col.when_some(self.github_issues_error.clone(), |c, err_hint| {
                                    c.child(
                                        div()
                                            .p_3()
                                            .rounded(px(6.))
                                            .bg(bg_canvas())
                                            .border_1()
                                            .border_color(border_subtle())
                                            .text_size(text_meta())
                                            .text_color(text_secondary())
                                            .child(SharedString::from(err_hint)),
                                    )
                                })
                            })
                            .when(empty_all && !(filter == 3 && self.github_issues_error.is_some()), |col| {
                                col.child(
                                    div()
                                        .p_4()
                                        .text_center()
                                        .text_size(text_body())
                                        .text_color(text_muted())
                                        .child("No matching agent tasks, dev ports, GitHub issues, or open tabs."),
                                )
                            }),
                    ),
            )
    }

    // =========================================================================
    // 2. Resource Manager, Workspace Cleanup & Sparse Presets (`Ctrl+Alt+M`)
    // =========================================================================

    pub fn render_resource_manager_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (mw, mh) = modal_viewport_size(window, 56.0, 42.0);
        let snap = &self.resource_snapshot;
        let active_tab = self.resource_tab;
        let selected_repo_root = self
            .repos
            .get(self.selected_repo)
            .map(|r| r.summary.root.clone());

        let ram_text = if snap.total_memory_mb > 0 {
            format!(
                "RAM {:.1} / {:.1} GB",
                snap.used_memory_mb as f64 / 1024.0,
                snap.total_memory_mb as f64 / 1024.0
            )
        } else {
            "RAM —".to_string()
        };
        let disk_text = if snap.disk_total_gb > 0 {
            format!("Disk {} GB free / {} GB", snap.disk_free_gb, snap.disk_total_gb)
        } else {
            "Disk —".to_string()
        };

        v_flex()
            .w(mw)
            .max_h(mh)
            .rounded(px(10.))
            .bg(bg_surface())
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
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(Icon::new(LucideIcon::Cpu).size(icon_sm()).text_color(accent()))
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child("RESOURCE MANAGER & WORKTREE CLEANUP"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(bg_elevated())
                                            .text_size(text_meta())
                                            .text_color(text_secondary())
                                            .child(SharedString::from(ram_text)),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(bg_elevated())
                                            .text_size(text_meta())
                                            .text_color(if snap.disk_low_warning {
                                                danger()
                                            } else {
                                                success()
                                            })
                                            .child(SharedString::from(disk_text)),
                                    )
                                    .child(
                                        Button::new("res-refresh-btn")
                                            .secondary()
                                            .small()
                                            .loading(self.resource_loading || self.cleanup_loading)
                                            .icon(LucideIcon::RefreshCw)
                                            .label("Refresh")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_resource_snapshot(false, cx);
                                                this.refresh_cleanup_candidates(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("res-close-btn")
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
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("res-tab-0")
                                    .small()
                                    .with_variant(if active_tab == 0 {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(SharedString::from(format!(
                                        "Processes & Ports ({} / {})",
                                        snap.ports.len(),
                                        snap.processes.len()
                                    )))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.resource_tab = 0;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("res-tab-1")
                                    .small()
                                    .with_variant(if active_tab == 1 {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(SharedString::from(format!(
                                        "Workspace Cleanup ({})",
                                        self.cleanup_candidates.len()
                                    )))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.resource_tab = 1;
                                        if this.cleanup_candidates.is_empty() {
                                            this.refresh_cleanup_candidates(cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("res-tab-2")
                                    .small()
                                    .with_variant(if active_tab == 2 {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(SharedString::from(format!(
                                        "Sparse Checkout Presets ({})",
                                        self.settings.sparse_checkout_presets.len()
                                    )))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.resource_tab = 2;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("res-modal-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_3()
                    .child(match active_tab {
                        0 => self.render_resource_processes_tab(cx).into_any_element(),
                        1 => self
                            .render_resource_cleanup_tab(selected_repo_root, cx)
                            .into_any_element(),
                        _ => self
                            .render_sparse_presets_tab(selected_repo_root, cx)
                            .into_any_element(),
                    }),
            )
    }

    fn render_resource_processes_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = &self.resource_snapshot;
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(text_badge())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_muted())
                            .child(format!("LISTENING DEV SERVER PORTS ({})", snap.ports.len())),
                    )
                    .when(snap.ports.is_empty(), |col| {
                        col.child(
                            div()
                                .p_2()
                                .rounded(px(6.))
                                .bg(bg_canvas())
                                .text_size(text_meta())
                                .text_color(text_muted())
                                .child("No active localhost dev server ports detected."),
                        )
                    })
                    .children(snap.ports.iter().enumerate().map(|(ix, port)| {
                        let url = port.url.clone();
                        let pid = port.pid;
                        let pnum = port.port;
                        let cwd_str = port
                            .cwd
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| port.command_line.clone());
                        h_flex()
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .rounded(px(4.))
                                                    .bg(accent_bg())
                                                    .font_family(mono_font_family())
                                                    .text_size(text_badge())
                                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                                    .text_color(success())
                                                    .child(format!(":{pnum}")),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(text_primary())
                                                    .child(SharedString::from(format!(
                                                        "{} · PID {} · {} MB",
                                                        port.process_name, port.pid, port.memory_mb
                                                    ))),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(cwd_str)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(("res-port-open", ix))
                                            .secondary()
                                            .small()
                                            .icon(LucideIcon::ExternalLink)
                                            .label("Open")
                                            .on_click(cx.listener(move |_, _, _, _| {
                                                open_url_in_system_browser(&url);
                                            })),
                                    )
                                    .child(
                                        Button::new(("res-port-kill", ix))
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::Trash)
                                            .label("Kill")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                match terminate_process_pid(pid) {
                                                    Ok(()) => {
                                                        this.set_notice(
                                                            format!("Terminated PID {pid} on :{pnum}"),
                                                            false,
                                                            cx,
                                                        );
                                                        this.refresh_resource_snapshot(false, cx);
                                                    }
                                                    Err(e) => {
                                                        this.set_notice(format!("{e}"), true, cx);
                                                    }
                                                }
                                            })),
                                    ),
                            )
                    })),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(text_badge())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_muted())
                            .child(format!(
                                "ACTIVE AGENT & DEV PROCESSES ({})",
                                snap.processes.len()
                            )),
                    )
                    .when(snap.processes.is_empty(), |col| {
                        col.child(
                            div()
                                .p_2()
                                .rounded(px(6.))
                                .bg(bg_canvas())
                                .text_size(text_meta())
                                .text_color(text_muted())
                                .child("No active agent CLI or dev runtime processes found."),
                        )
                    })
                    .children(snap.processes.iter().enumerate().map(|(ix, proc)| {
                        let pid = proc.pid;
                        let name = proc.name.clone();
                        h_flex()
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .when(proc.is_agent_cli, |r| {
                                                r.child(
                                                    div()
                                                        .px_1p5()
                                                        .rounded(px(4.))
                                                        .bg(accent_bg())
                                                        .text_size(text_badge())
                                                        .text_color(accent())
                                                        .child("AGENT"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(text_primary())
                                                    .child(SharedString::from(format!(
                                                        "{} (PID {})",
                                                        proc.name, proc.pid
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .text_color(if proc.memory_mb >= 1024 {
                                                        warning()
                                                    } else {
                                                        text_muted()
                                                    })
                                                    .child(format!("{} MB", proc.memory_mb)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(proc.command_line.clone())),
                                    ),
                            )
                            .child(
                                Button::new(("res-proc-kill", ix))
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::X)
                                    .label("Kill")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        match terminate_process_pid(pid) {
                                            Ok(()) => {
                                                this.set_notice(
                                                    format!("Terminated {name} (PID {pid})"),
                                                    false,
                                                    cx,
                                                );
                                                this.refresh_resource_snapshot(false, cx);
                                            }
                                            Err(e) => {
                                                this.set_notice(format!("{e}"), true, cx);
                                            }
                                        }
                                    })),
                            )
                    })),
            )
    }

    fn render_resource_cleanup_tab(
        &self,
        repo_root: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total_reclaimable: u64 = self
            .cleanup_candidates
            .iter()
            .filter(|c| !c.is_main && !c.is_locked && !c.is_dirty && (c.is_merged || c.is_prunable))
            .map(|c| c.size_bytes)
            .sum();
        let merged_clean_paths: Vec<(PathBuf, String)> = self
            .cleanup_candidates
            .iter()
            .filter(|c| !c.is_main && !c.is_locked && !c.is_dirty && c.is_merged)
            .map(|c| (c.path.clone(), c.branch.clone()))
            .collect();

        v_flex()
            .gap_2p5()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .p_2p5()
                    .rounded(px(6.))
                    .bg(bg_canvas())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child(SharedString::from(format!(
                                        "Reclaimable Worktree Disk: {}",
                                        format_bytes_human(total_reclaimable)
                                    ))),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child("Disk sizes safely skip Windows NTFS junctions / symlinks."),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when_some(repo_root.clone(), |r, rr| {
                                let rr_prune = rr.clone();
                                let rr_bulk = rr;
                                let bulk_list = merged_clean_paths.clone();
                                r.child(
                                    Button::new("cleanup-prune-btn")
                                        .secondary()
                                        .small()
                                        .label("Prune Stale")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let r2 = rr_prune.clone();
                                            let rt = Arc::clone(&this.tokio_rt);
                                            cx.spawn(async move |this, cx| {
                                                let out = rt
                                                    .spawn_blocking(move || prune_worktrees(&r2))
                                                    .await;
                                                let _ = this.update(cx, |v, cx| {
                                                    match out {
                                                        Ok(Ok(_)) => v.set_notice(
                                                            "Pruned stale Git worktree references",
                                                            false,
                                                            cx,
                                                        ),
                                                        Ok(Err(e)) => {
                                                            v.set_notice(format!("{e}"), true, cx)
                                                        }
                                                        Err(e) => {
                                                            v.set_notice(format!("{e}"), true, cx)
                                                        }
                                                    }
                                                    v.refresh_cleanup_candidates(cx);
                                                });
                                            })
                                            .detach();
                                        })),
                                )
                                .when(!bulk_list.is_empty(), |r2| {
                                    r2.child(
                                        Button::new("cleanup-delete-merged-btn")
                                            .primary()
                                            .small()
                                            .icon(LucideIcon::Trash)
                                            .label(SharedString::from(format!(
                                                "Delete Merged Clean ({})",
                                                bulk_list.len()
                                            )))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let r2 = rr_bulk.clone();
                                                let targets = bulk_list.clone();
                                                let rt = Arc::clone(&this.tokio_rt);
                                                cx.spawn(async move |this, cx| {
                                                    let removed = rt
                                                        .spawn_blocking(move || {
                                                            let mut ok = 0usize;
                                                            for (wt_p, br) in targets {
                                                                if remove_worktree(
                                                                    &r2,
                                                                    &wt_p,
                                                                    false,
                                                                    Some(&br),
                                                                )
                                                                .is_ok()
                                                                {
                                                                    ok += 1;
                                                                }
                                                            }
                                                            let _ = prune_worktrees(&r2);
                                                            ok
                                                        })
                                                        .await
                                                        .unwrap_or(0);
                                                    let _ = this.update(cx, |v, cx| {
                                                        v.set_notice(
                                                            format!("Removed {removed} merged clean worktree(s)"),
                                                            false,
                                                            cx,
                                                        );
                                                        v.refresh_cleanup_candidates(cx);
                                                    });
                                                })
                                                .detach();
                                            })),
                                    )
                                })
                            }),
                    ),
            )
            .when(self.cleanup_loading, |col| {
                col.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .p_3()
                        .child(Spinner::new().small())
                        .child("Scanning worktrees and measuring disk usage..."),
                )
            })
            .when(!self.cleanup_loading && self.cleanup_candidates.is_empty(), |col| {
                col.child(
                    div()
                        .p_3()
                        .text_size(text_body())
                        .text_color(text_muted())
                        .child("No Git worktrees found for the active repository."),
                )
            })
            .children(self.cleanup_candidates.iter().enumerate().map(|(ix, c)| {
                let can_remove = !c.is_main && !c.is_locked;
                let rr_opt = repo_root.clone();
                let wt_path = c.path.clone();
                let br_name = c.branch.clone();
                let is_dirty = c.is_dirty;
                h_flex()
                    .px_2p5()
                    .py_2()
                    .rounded(px(6.))
                    .bg(bg_canvas())
                    .border_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child(SharedString::from(c.branch.clone())),
                                    )
                                    .when(c.is_main, |r| {
                                        r.child(
                                            div()
                                                .px_1p5()
                                                .rounded(px(4.))
                                                .bg(accent_bg())
                                                .text_size(text_badge())
                                                .text_color(accent())
                                                .child("MAIN"),
                                        )
                                    })
                                    .when(c.is_merged, |r| {
                                        r.child(
                                            div()
                                                .px_1p5()
                                                .rounded(px(4.))
                                                .bg(bg_elevated())
                                                .text_size(text_badge())
                                                .text_color(success())
                                                .child("MERGED"),
                                        )
                                    })
                                    .when(c.is_dirty, |r| {
                                        r.child(
                                            div()
                                                .px_1p5()
                                                .rounded(px(4.))
                                                .bg(bg_elevated())
                                                .text_size(text_badge())
                                                .text_color(warning())
                                                .child(format!("{} dirty", c.dirty_files)),
                                        )
                                    })
                                    .when(c.size_bytes > 0, |r| {
                                        r.child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .child(SharedString::from(format_bytes_human(
                                                    c.size_bytes,
                                                ))),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .truncate()
                                    .child(SharedString::from(c.path.display().to_string())),
                            ),
                    )
                    .when(can_remove, |r| {
                        r.when_some(rr_opt, |r2, rr| {
                            r2.child(
                                Button::new(("wt-cleanup-rm", ix))
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::Trash)
                                    .label(if is_dirty { "Force Remove" } else { "Remove" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let r3 = rr.clone();
                                        let wp = wt_path.clone();
                                        let br = br_name.clone();
                                        let br_msg = br.clone();
                                        let rt = Arc::clone(&this.tokio_rt);
                                        cx.spawn(async move |this, cx| {
                                            let res = rt
                                                .spawn_blocking(move || {
                                                    remove_worktree(&r3, &wp, is_dirty, Some(&br))
                                                })
                                                .await;
                                            let _ = this.update(cx, |v, cx| {
                                                match res {
                                                    Ok(Ok(())) => v.set_notice(
                                                        format!("Removed worktree '{br_msg}'"),
                                                        false,
                                                        cx,
                                                    ),
                                                    Ok(Err(e)) => {
                                                        v.set_notice(format!("{e}"), true, cx)
                                                    }
                                                    Err(e) => {
                                                        v.set_notice(format!("{e}"), true, cx)
                                                    }
                                                }
                                                v.refresh_cleanup_candidates(cx);
                                            });
                                        })
                                        .detach();
                                    })),
                            )
                        })
                    })
            }))
    }

    fn render_sparse_presets_tab(
        &self,
        repo_root: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .p_2p5()
                    .gap_2()
                    .rounded(px(6.))
                    .bg(bg_canvas())
                    .border_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .text_size(text_body())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_primary())
                            .child("New Monorepo Sparse Checkout Preset"),
                    )
                    .child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_muted())
                            .child("Apply `git sparse-checkout set --cone` to materialize only selected folders in huge monorepos."),
                    )
                    .child(Input::new(&self.sparse_preset_name_input).cleanable(true))
                    .child(Input::new(&self.sparse_preset_dirs_input).cleanable(true))
                    .child(
                        h_flex()
                            .justify_end()
                            .child(
                                Button::new("sparse-save-preset-btn")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Plus)
                                    .label("Save Preset")
                                    .on_click(cx.listener({
                                        let rr_opt = repo_root.clone();
                                        move |this, _, window, cx| {
                                            let name = this
                                                .sparse_preset_name_input
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .to_string();
                                            let raw_dirs = this
                                                .sparse_preset_dirs_input
                                                .read(cx)
                                                .value()
                                                .to_string();
                                            let dirs: Vec<String> = raw_dirs
                                                .split([',', ';', '\n'])
                                                .map(|s| s.trim().to_string())
                                                .filter(|s| !s.is_empty())
                                                .collect();
                                            if name.is_empty() || dirs.is_empty() {
                                                this.set_notice(
                                                    "Enter both a preset name and comma-separated directories",
                                                    true,
                                                    cx,
                                                );
                                                return;
                                            }
                                            this.settings.sparse_checkout_presets.push(
                                                SparseCheckoutPreset {
                                                    name: name.clone(),
                                                    repo_root: rr_opt
                                                        .as_ref()
                                                        .map(|p| p.display().to_string()),
                                                    directories: dirs,
                                                },
                                            );
                                            this.sync_shared_settings();
                                            let s = this.settings.clone();
                                            this.tokio_rt.spawn_blocking(move || {
                                                let _ = save_settings(&s);
                                            });
                                            this.sparse_preset_name_input
                                                .update(cx, |i, cx| i.set_value("", window, cx));
                                            this.sparse_preset_dirs_input
                                                .update(cx, |i, cx| i.set_value("", window, cx));
                                            this.set_notice(
                                                format!("Saved sparse preset '{name}'"),
                                                false,
                                                cx,
                                            );
                                            cx.notify();
                                        }
                                    })),
                            ),
                    ),
            )
            .when(self.settings.sparse_checkout_presets.is_empty(), |col| {
                col.child(
                    div()
                        .p_2()
                        .text_size(text_meta())
                        .text_color(text_muted())
                        .child("No saved sparse checkout presets yet."),
                )
            })
            .children(
                self.settings
                    .sparse_checkout_presets
                    .iter()
                    .enumerate()
                    .map(|(ix, preset)| {
                        let dirs = preset.directories.clone();
                        let dirs_label = preset.directories.join(", ");
                        let name = preset.name.clone();
                        let rr_apply = repo_root.clone();
                        h_flex()
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child(SharedString::from(name.clone())),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font_family())
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(dirs_label)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .when_some(rr_apply, |r, rr| {
                                        let d_apply = dirs.clone();
                                        let n_apply = name.clone();
                                        r.child(
                                            Button::new(("sparse-apply", ix))
                                                .primary()
                                                .small()
                                                .label("Apply to Repo")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    let rr2 = rr.clone();
                                                    let d2 = d_apply.clone();
                                                    let n2 = n_apply.clone();
                                                    let rt = Arc::clone(&this.tokio_rt);
                                                    cx.spawn_in(window, async move |this, cx| {
                                                        let res = rt
                                                            .spawn_blocking(move || {
                                                                apply_sparse_checkout(&rr2, &d2)
                                                            })
                                                            .await;
                                                        let _ = this.update_in(cx, |v, win, cx| {
                                                            match res {
                                                                Ok(Ok(())) => {
                                                                    v.set_notice(
                                                                        format!("Applied sparse checkout '{n2}'"),
                                                                        false,
                                                                        cx,
                                                                    );
                                                                    v.refresh_all_repos(win, cx);
                                                                }
                                                                Ok(Err(e)) => v.set_notice(
                                                                    format!("Sparse checkout failed: {e}"),
                                                                    true,
                                                                    cx,
                                                                ),
                                                                Err(e) => v.set_notice(
                                                                    format!("{e}"),
                                                                    true,
                                                                    cx,
                                                                ),
                                                            }
                                                        });
                                                    })
                                                    .detach();
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new(("sparse-del", ix))
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::Trash)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if ix < this.settings.sparse_checkout_presets.len() {
                                                    this.settings.sparse_checkout_presets.remove(ix);
                                                    this.sync_shared_settings();
                                                    let s = this.settings.clone();
                                                    this.tokio_rt.spawn_blocking(move || {
                                                        let _ = save_settings(&s);
                                                    });
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            )
                    }),
            )
    }

    // =========================================================================
    // 3. Floating Mini Agent Dashboard (`OverlayMode::FloatingDashboard`, `Ctrl+Alt+D`)
    // =========================================================================

    pub fn render_floating_dashboard_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (mw, mh) = modal_viewport_size(window, 60.0, 36.0);
        let items = self.agent_hub.read(cx).snapshot_inbox_items();

        let mut needs_you = Vec::new();
        let mut working = Vec::new();
        let mut ready = Vec::new();
        for item in items {
            match item.bucket() {
                InboxBucket::NeedsAttention | InboxBucket::FailedOrExited => needs_you.push(item),
                InboxBucket::Running => working.push(item),
                InboxBucket::ReadyForReview => ready.push(item),
            }
        }

        let render_col = |id_prefix: &'static str,
                          heading: String,
                          accent_col: gpui_kit::Hsla,
                          list: Vec<crate::agent_inbox::InboxItem>,
                          cx: &mut Context<Self>|
         -> AnyElement {
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .rounded(px(8.))
                .bg(bg_canvas())
                .border_1()
                .border_color(border_subtle())
                .overflow_hidden()
                .child(
                    h_flex()
                        .px_2p5()
                        .py_2()
                        .border_b_1()
                        .border_color(border_subtle())
                        .items_center()
                        .gap_1p5()
                        .child(div().w(px(7.)).h(px(7.)).rounded(px(99.)).bg(accent_col))
                        .child(
                            div()
                                .text_size(text_meta())
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(text_primary())
                                .child(SharedString::from(heading)),
                        ),
                )
                .child(
                    div()
                        .id(id_prefix)
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .p_2()
                        .child(
                            v_flex()
                                .gap_1p5()
                                .when(list.is_empty(), |c| {
                                    c.child(
                                        div()
                                            .p_2()
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child("None"),
                                    )
                                })
                                .children(list.into_iter().enumerate().map(|(ix, it)| {
                                    let pid = it.project_id.clone();
                                    let tid = it.task_id.clone();
                                    v_flex()
                                        .id((SharedString::from(format!("{id_prefix}-card")), ix))
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(6.))
                                        .bg(bg_surface())
                                        .border_1()
                                        .border_color(border_subtle())
                                        .cursor_pointer()
                                        .hover(|s| s.bg(bg_elevated()).border_color(accent()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.jump_to_agent_task(
                                                pid.clone(),
                                                tid.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(text_body())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(SharedString::from(it.title)),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .flex_wrap()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .text_color(text_muted())
                                                        .child(SharedString::from(it.project_name)),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .font_family(mono_font_family())
                                                        .text_color(accent())
                                                        .child(SharedString::from(it.branch_label)),
                                                )
                                                .when(
                                                    it.diff_additions > 0 || it.diff_deletions > 0,
                                                    |r| {
                                                        r.child(
                                                            div()
                                                                .text_size(text_badge())
                                                                .text_color(success())
                                                                .child(format!(
                                                                    "+{} -{}",
                                                                    it.diff_additions,
                                                                    it.diff_deletions
                                                                )),
                                                        )
                                                    },
                                                )
                                                .children(it.active_ports.iter().take(2).map(|p| {
                                                    div()
                                                        .px_1()
                                                        .rounded(px(3.))
                                                        .bg(bg_elevated())
                                                        .text_size(text_badge())
                                                        .text_color(success())
                                                        .child(format!(":{p}"))
                                                })),
                                        )
                                })),
                        ),
                )
                .into_any_element()
        };

        let col1 = render_col(
            "dash-col-needs",
            format!("Needs You ({})", needs_you.len()),
            warning(),
            needs_you,
            cx,
        );
        let col2 = render_col(
            "dash-col-working",
            format!("Working ({})", working.len()),
            accent(),
            working,
            cx,
        );
        let col3 = render_col(
            "dash-col-ready",
            format!("Ready / Done ({})", ready.len()),
            success(),
            ready,
            cx,
        );

        v_flex()
            .w(mw)
            .h(mh)
            .rounded(px(10.))
            .bg(bg_surface())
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
            .child(
                h_flex()
                    .p_3()
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(LucideIcon::Bot).size(icon_sm()).text_color(accent()))
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child("FLOATING AGENT DASHBOARD (Ctrl+Alt+D)"),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("dash-open-hub")
                                    .secondary()
                                    .small()
                                    .label("Open Full Hub")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.overlay = OverlayMode::None;
                                        if !this.dual_mode.agent_hub_active {
                                            this.toggle_agent_hub_mode(window, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("dash-close")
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
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .gap_3()
                    .child(col1)
                    .child(col2)
                    .child(col3),
            )
    }

    // =========================================================================
    // 4. Native Paginated CSV / TSV Table Viewer
    // =========================================================================

    pub fn render_csv_table_view(
        &self,
        tab_id: u64,
        raw_text: &str,
        delimiter: char,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        const PAGE_SIZE: usize = 100;
        let rows = parse_csv_rows(raw_text, delimiter);
        let headers: Vec<String> = rows.first().cloned().unwrap_or_default();
        let data_rows = if rows.len() > 1 { &rows[1..] } else { &[] };
        let col_count = rows.iter().map(Vec::len).max().unwrap_or(0).min(48);

        let total_rows = data_rows.len();
        let total_pages = (total_rows + PAGE_SIZE - 1).max(1) / PAGE_SIZE;
        let page = self
            .csv_page_by_tab
            .get(&tab_id)
            .copied()
            .unwrap_or(0)
            .min(total_pages.saturating_sub(1));
        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(total_rows);
        let page_slice = if start < end {
            &data_rows[start..end]
        } else {
            &[]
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
                    .bg(bg_surface())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(text_meta())
                            .text_color(text_secondary())
                            .child(SharedString::from(format!(
                                "{} rows · {} columns (click any cell to copy)",
                                total_rows, col_count
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new(("csv-prev", tab_id))
                                    .ghost()
                                    .small()
                                    .disabled(page == 0)
                                    .label("Prev")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let cur = this.csv_page_by_tab.get(&tab_id).copied().unwrap_or(0);
                                        this.csv_page_by_tab.insert(tab_id, cur.saturating_sub(1));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child(format!("Page {} / {}", page + 1, total_pages)),
                            )
                            .child(
                                Button::new(("csv-next", tab_id))
                                    .ghost()
                                    .small()
                                    .disabled(page + 1 >= total_pages)
                                    .label("Next")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let cur = this.csv_page_by_tab.get(&tab_id).copied().unwrap_or(0);
                                        this.csv_page_by_tab.insert(tab_id, (cur + 1).min(total_pages.saturating_sub(1)));
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id(("csv-table-scroll", tab_id))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_scroll()
                    .child(
                        v_flex()
                            .min_w_full()
                            // Header row
                            .when(col_count > 0, |tbl| {
                                tbl.child(
                                    h_flex()
                                        .bg(bg_elevated())
                                        .border_b_1()
                                        .border_color(border_strong())
                                        .child(
                                            div()
                                                .w(px(52.))
                                                .flex_shrink_0()
                                                .px_2()
                                                .py_1p5()
                                                .border_r_1()
                                                .border_color(border_subtle())
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_muted())
                                                .child("#"),
                                        )
                                        .children((0..col_count).map(|cix| {
                                            let h_val = headers
                                                .get(cix)
                                                .cloned()
                                                .unwrap_or_else(|| format!("Col {}", cix + 1));
                                            div()
                                                .w(px(165.))
                                                .flex_shrink_0()
                                                .px_2()
                                                .py_1p5()
                                                .border_r_1()
                                                .border_color(border_subtle())
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(accent())
                                                .truncate()
                                                .child(SharedString::from(h_val))
                                        })),
                                )
                            })
                            // Data rows
                            .children(page_slice.iter().enumerate().map(|(rix, row)| {
                                let abs_row_num = start + rix + 1;
                                let row_bg = if rix % 2 == 0 {
                                    bg_canvas()
                                } else {
                                    bg_surface()
                                };
                                h_flex()
                                    .bg(row_bg)
                                    .border_b_1()
                                    .border_color(border_subtle())
                                    .child(
                                        div()
                                            .w(px(52.))
                                            .flex_shrink_0()
                                            .px_2()
                                            .py_1()
                                            .border_r_1()
                                            .border_color(border_subtle())
                                            .font_family(mono_font_family())
                                            .text_size(text_meta())
                                            .text_color(text_muted())
                                            .child(abs_row_num.to_string()),
                                    )
                                    .children((0..col_count).map(|cix| {
                                        let cell = row.get(cix).cloned().unwrap_or_default();
                                        let copy_val = cell.clone();
                                        div()
                                            .id((
                                                SharedString::from(format!("csv-c-{tab_id}-{rix}")),
                                                cix,
                                            ))
                                            .w(px(165.))
                                            .flex_shrink_0()
                                            .px_2()
                                            .py_1()
                                            .border_r_1()
                                            .border_color(border_subtle())
                                            .cursor_pointer()
                                            .hover(|s| s.bg(bg_elevated()))
                                            .text_size(text_meta())
                                            .text_color(text_primary())
                                            .truncate()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_val.clone(),
                                                ));
                                                this.set_notice("Copied cell value", false, cx);
                                            }))
                                            .child(SharedString::from(cell))
                                    }))
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_csv_handles_quotes_commas_and_escaped_quotes() {
        let src = "name,role,note\r\n\"Alice, M.\",Admin,\"Said \"\"hello\"\"\"\nBob,User,plain\n";
        let rows = parse_csv_rows(src, ',');
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec!["name", "role", "note"]);
        assert_eq!(rows[1], vec!["Alice, M.", "Admin", "Said \"hello\""]);
        assert_eq!(rows[2], vec!["Bob", "User", "plain"]);
    }

    #[test]
    fn parse_tsv_splits_by_tab() {
        let src = "id\tvalue\n1\talpha\n2\tbeta";
        let rows = parse_csv_rows(src, '\t');
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], vec!["1", "alpha"]);
        assert_eq!(rows[2], vec!["2", "beta"]);
    }

    #[test]
    fn format_bytes_human_scales_cleanly() {
        assert_eq!(format_bytes_human(512), "512 B");
        assert_eq!(format_bytes_human(2048), "2 KB");
        assert_eq!(format_bytes_human(5 * 1024 * 1024), "5.0 MB");
    }
}
