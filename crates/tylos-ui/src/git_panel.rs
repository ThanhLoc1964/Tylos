//! Multi-repository Source Control panel modeled on familiar VS Code / Cursor workflows:
//! collapsible multi-repo switcher, top-level branch & Pull/Push/Fetch sync bar, clearly
//! bordered Commit composer with full-width primary Commit CTA, collapsible Staged/Changes
//! sections with Folder Tree & Compact 1-Line List modes, and collapsible Commits/Stashes.

use crate::state::{ContextMenuTarget, OpenTab, PendingConfirm, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClipboardItem, Context, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, div, prelude::FluentBuilder as _, px, rems,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tylos_git::{
    ChangedFile, FileStatus, GitActionErrorKind, abort_git_operation, cherry_pick_commit,
    detect_in_progress_git_op, inspect_merge_conflicts, inspect_pr_checks_detailed,
    list_commit_graph, resolve_conflict_side, revert_commit,
};

fn split_file_and_dir(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, file)) => (file, dir),
        None => (path, ""),
    }
}

/// Keeps deep parent paths readable in narrow Source Control sidebars by preserving the
/// closest two segments (`…/surveys/components`) instead of truncating off the meaningful tail.
fn format_compact_dir(dir: &str) -> String {
    let trimmed = dir.trim().trim_matches('/');
    if trimmed.is_empty() || trimmed.chars().count() <= 32 {
        return trimmed.to_string();
    }
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        return trimmed.to_string();
    }
    let tail = format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    if tail.chars().count() < trimmed.chars().count() {
        tail
    } else {
        trimmed.to_string()
    }
}

/// Returns just the closest folder segment for compact 1-line flat list rows.
fn immediate_parent_folder(dir: &str) -> &str {
    dir.trim().trim_matches('/').rsplit('/').next().unwrap_or("")
}

/// Groups changed files by parent directory (root-level files first under `""`, then
/// alphabetically sorted folder buckets) while preserving file order inside each folder.
fn group_changed_files_by_dir(files: &[ChangedFile]) -> Vec<(String, Vec<usize>)> {
    let mut root_files = Vec::new();
    let mut by_dir: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (ix, file) in files.iter().enumerate() {
        let (_, dir) = split_file_and_dir(&file.path);
        let norm_dir = dir.trim().trim_matches('/').to_string();
        if norm_dir.is_empty() {
            root_files.push(ix);
        } else {
            by_dir.entry(norm_dir).or_default().push(ix);
        }
    }
    let mut out = Vec::with_capacity(by_dir.len() + usize::from(!root_files.is_empty()));
    if !root_files.is_empty() {
        out.push((String::new(), root_files));
    }
    out.extend(by_dir);
    out
}

fn format_tracking(ahead: usize, behind: usize) -> String {
    match (ahead, behind) {
        (0, 0) => String::new(),
        (a, 0) => format!("↑{a}"),
        (0, b) => format!("↓{b}"),
        (a, b) => format!("↑{a} ↓{b}"),
    }
}

fn format_relative_time(timestamp: i64) -> String {
    if timestamp <= 0 {
        return String::new();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(timestamp);
    let secs = (now - timestamp).max(0);
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 604_800 {
        format!("{}d ago", secs / 86_400)
    } else if secs < 2_592_000 {
        format!("{}w ago", secs / 604_800)
    } else if secs < 31_536_000 {
        format!("{}mo ago", secs / 2_592_000)
    } else {
        format!("{}y ago", secs / 31_536_000)
    }
}

impl TylosAppView {
    /// Refreshes 7-state merge conflicts, in-progress Git op (merge/rebase/cherry-pick), and Visual Git Graph (if open).
    pub fn refresh_active_repo_conflicts_and_graph(&mut self, cx: &mut Context<Self>) {
        let Some(repo_root) = self
            .repos
            .get(self.selected_repo)
            .map(|r| r.summary.root.clone())
        else {
            self.git_conflicts.clear();
            self.git_in_progress_op = None;
            self.git_graph_commits.clear();
            return;
        };
        let load_graph = self.git_graph_open;
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let (conflicts, in_op, graph) = rt
                .spawn_blocking(move || {
                    let c = inspect_merge_conflicts(&repo_root).unwrap_or_default();
                    let op = detect_in_progress_git_op(&repo_root);
                    let g = if load_graph {
                        list_commit_graph(&repo_root, 60).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    (c, op, g)
                })
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |v, cx| {
                v.git_conflicts = conflicts;
                v.git_in_progress_op = in_op;
                if load_graph {
                    v.git_graph_commits = graph;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Queries PR checks and failing CI job log excerpts via `gh pr checks` + `gh run view --log-failed`.
    pub fn refresh_active_repo_pr_checks(&mut self, cx: &mut Context<Self>) {
        let Some(repo_root) = self
            .repos
            .get(self.selected_repo)
            .map(|r| r.summary.root.clone())
        else {
            return;
        };
        if self.pr_checks_loading {
            return;
        }
        self.pr_checks_loading = true;
        cx.notify();

        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn(async move |this, cx| {
            let res = rt
                .spawn_blocking(move || inspect_pr_checks_detailed(&repo_root))
                .await;
            let _ = this.update(cx, |v, cx| {
                v.pr_checks_loading = false;
                match res {
                    Ok(Ok(report)) => {
                        let summary = format!(
                            "PR Checks: {} pass, {} fail, {} pending",
                            report.passing_count, report.failing_count, report.pending_count
                        );
                        let has_fail = report.failing_count > 0;
                        v.pr_checks_report = Some(report);
                        v.set_notice(summary, has_fail, cx);
                    }
                    Ok(Err(e)) => {
                        v.set_notice(format!("PR Checks: {e}"), true, cx);
                    }
                    Err(e) => {
                        v.set_notice(format!("PR Checks task failed: {e}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_git_graph_commit_action(
        &mut self,
        repo_root: PathBuf,
        hash: String,
        short_hash: String,
        is_revert: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rt = Arc::clone(&self.tokio_rt);
        cx.spawn_in(window, async move |this, cx| {
            let res = rt
                .spawn_blocking(move || {
                    if is_revert {
                        revert_commit(&repo_root, &hash)
                    } else {
                        cherry_pick_commit(&repo_root, &hash)
                    }
                })
                .await;
            let _ = this.update_in(cx, |v, win, cx| {
                let verb = if is_revert { "Reverted" } else { "Cherry-picked" };
                match res {
                    Ok(Ok(_)) => v.set_notice(format!("{verb} {short_hash}"), false, cx),
                    Ok(Err(e)) => v.set_notice(format!("{verb} {short_hash} failed: {e}"), true, cx),
                    Err(e) => v.set_notice(format!("{e}"), true, cx),
                }
                v.refresh_all_repos(win, cx);
            });
        })
        .detach();
    }

    pub fn render_git_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.repos.is_empty() {
            let msg = if self.git_busy {
                format!(
                    "Scanning {} Git repository(ies)...",
                    self.repo_roots.len().max(1)
                )
            } else if !self.repo_roots.is_empty() {
                format!(
                    "Found {} repository root(s), waiting to inspect.",
                    self.repo_roots.len()
                )
            } else {
                "No Git repositories detected in the active workspace.".to_string()
            };

            return v_flex()
                .flex_1()
                .min_h_0()
                .p_3()
                .gap_3()
                .child(
                    div()
                        .text_size(text_body())
                        .text_color(text_secondary())
                        .child(SharedString::from(msg)),
                )
                .child(
                    Button::new("git-empty-refresh")
                        .secondary()
                        .small()
                        .loading(self.git_busy)
                        .icon(LucideIcon::RefreshCw)
                        .label(if self.git_busy {
                            "Scanning..."
                        } else {
                            "Scan Repositories"
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.refresh_all_repos(window, cx);
                        })),
                )
                .into_any_element();
        }

        let selected_idx = self.selected_repo.min(self.repos.len().saturating_sub(1));
        let active_repo = self.repos[selected_idx].clone();
        let repo_root = active_repo.summary.root.clone();
        let total_repos = self.repos.len();
        let dirty_repo_count = self
            .repos
            .iter()
            .filter(|r| !r.staged.is_empty() || !r.unstaged.is_empty())
            .count();

        // Sort dirty repositories to the top, preserving workspace order inside each group.
        let mut ordered_indices: Vec<usize> = (0..total_repos).collect();
        ordered_indices.sort_by_key(|&ix| {
            let r = &self.repos[ix];
            let is_dirty = !r.staged.is_empty() || !r.unstaged.is_empty();
            (!is_dirty, ix)
        });

        let show_dirty_only = self.git_filter_dirty_only && dirty_repo_count > 0;
        let visible_indices: Vec<usize> = ordered_indices
            .into_iter()
            .filter(|&ix| {
                if !show_dirty_only {
                    return true;
                }
                let r = &self.repos[ix];
                ix == selected_idx || !r.staged.is_empty() || !r.unstaged.is_empty()
            })
            .collect();

        let ai_generating = self.ai_generating;
        let git_busy = self.git_busy;
        let repos_expanded = self.git_repos_expanded;
        let branches_expanded = self.git_branches_expanded;
        let commits_expanded = self.git_commits_expanded;
        let stashes_expanded = self.git_stashes_expanded;
        let git_amend = self.git_amend;
        let active_total_changes = active_repo.staged.len() + active_repo.unstaged.len();
        let active_tracking = format_tracking(active_repo.summary.ahead, active_repo.summary.behind);

        let repo_rows: Vec<_> = visible_indices
            .into_iter()
            .map(|ix| {
                let repo = &self.repos[ix];
                let is_selected = ix == selected_idx;
                let repo_root_rclick = repo.summary.root.clone();
                let total_changes = repo.staged.len() + repo.unstaged.len();
                let tracking = format_tracking(repo.summary.ahead, repo.summary.behind);

                h_flex()
                    .id(("git-repo-item", ix))
                    .relative()
                    .h(rems(1.85))
                    .px_2()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .bg(if is_selected {
                        bg_elevated()
                    } else {
                        bg_sidebar()
                    })
                    .hover(|s| s.bg(bg_elevated()))
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_context_menu(
                                ev.position,
                                ContextMenuTarget::GitRepo {
                                    root: repo_root_rclick.clone(),
                                },
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_repo = ix;
                        this.git_hovered_file = None;
                        this.pr_checks_report = None;
                        this.pipelines_snapshot = None;
                        this.pipelines_selected_id = None;
                        this.pipelines_selected_job_id = None;
                        this.pipelines_job_log = None;
                        this.refresh_active_repo_conflicts_and_graph(cx);
                        this.refresh_active_repo_pipelines(true, cx);
                        cx.notify();
                    }))
                    .when(is_selected, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(4.))
                                .bottom(px(4.))
                                .w(px(2.))
                                .rounded_r(px(2.))
                                .bg(accent()),
                        )
                    })
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(text_body())
                                    .font_weight(if is_selected {
                                        gpui_kit::FontWeight::SEMIBOLD
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .text_color(if is_selected {
                                        text_primary()
                                    } else {
                                        text_secondary()
                                    })
                                    .truncate()
                                    .child(SharedString::from(repo.summary.name.clone())),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Icon::new(LucideIcon::GitBranch)
                                            .size(icon_xs())
                                            .text_color(text_muted()),
                                    )
                                    .child(
                                        div()
                                            .max_w(px(76.))
                                            .text_size(text_badge())
                                            .text_color(text_muted())
                                            .truncate()
                                            .child(SharedString::from(repo.summary.branch.clone())),
                                    )
                                    .when(!tracking.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_size(text_badge())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(accent())
                                                .flex_shrink_0()
                                                .child(SharedString::from(tracking)),
                                        )
                                    }),
                            ),
                    )
                    .when(total_changes > 0, |el| {
                        el.child(
                            div()
                                .min_w(px(20.))
                                .px_1p5()
                                .rounded(px(99.))
                                .bg(if is_selected {
                                    bg_canvas()
                                } else {
                                    bg_surface()
                                })
                                .flex_shrink_0()
                                .text_center()
                                .text_size(text_badge())
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(warning())
                                .child(total_changes.to_string()),
                        )
                    })
            })
            .collect();

        let has_local_changes = !active_repo.staged.is_empty() || !active_repo.unstaged.is_empty();
        let commit_has_text = !self.commit_input.read(cx).value().trim().is_empty();
        let ahead_cnt = active_repo.summary.ahead;
        let behind_cnt = active_repo.summary.behind;
        let active_git_error = self
            .git_error_banner
            .as_ref()
            .filter(|(p, _)| *p == repo_root)
            .map(|(_, err)| err.clone());
        let git_error_details_open = self.git_error_details_open;

        // VS Code / Cursor-style Smart Primary CTA:
        // When working tree is clean & commit box is empty, switch the primary CTA from disabled
        // Commit to 1-click Sync Changes / Pull / Push!
        let (primary_cta_label, primary_cta_icon, primary_cta_action, primary_cta_disabled): (
            String,
            LucideIcon,
            &'static str,
            bool,
        ) = if has_local_changes || git_amend || commit_has_text {
            let lbl = if git_amend {
                "Amend Commit".to_string()
            } else if !active_repo.staged.is_empty() {
                format!("Commit ({})", active_repo.staged.len())
            } else {
                "Commit".to_string()
            };
            (lbl, LucideIcon::Check, "commit", git_busy)
        } else if behind_cnt > 0 && ahead_cnt > 0 {
            (
                format!("Sync Changes ({behind_cnt}↓ {ahead_cnt}↑)"),
                LucideIcon::RefreshCw,
                "sync",
                git_busy,
            )
        } else if behind_cnt > 0 {
            (
                format!("Pull ({behind_cnt}↓)"),
                LucideIcon::ArrowDown,
                "pull",
                git_busy,
            )
        } else if ahead_cnt > 0 {
            (
                format!("Push ({ahead_cnt}↑)"),
                LucideIcon::ArrowUp,
                "push",
                git_busy,
            )
        } else {
            ("Commit".to_string(), LucideIcon::Check, "commit", true)
        };

        v_flex()
            .flex_1()
            .min_h_0()
            // 1. Collapsible Multi-Repo Accordion (auto-hidden when only 1 repo exists)
            .when(total_repos > 1, |el| {
                let repo_body = if repo_rows.len() <= 5 {
                    v_flex()
                        .px_1p5()
                        .pb_1p5()
                        .gap(px(1.))
                        .children(repo_rows)
                        .into_any_element()
                } else {
                    div()
                        .id("git-repo-list")
                        .h(px(152.))
                        .overflow_y_scrollbar()
                        .pl_1p5()
                        .pr_3()
                        .pb_1p5()
                        .child(v_flex().gap(px(1.)).children(repo_rows))
                        .into_any_element()
                };

                el.child(
                    v_flex()
                        .border_b_1()
                        .border_color(border_subtle())
                        .child(
                            h_flex()
                                .h(rems(2.05))
                                .px_2()
                                .gap_1p5()
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .id("git-toggle-repos")
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .items_center()
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.git_repos_expanded = !this.git_repos_expanded;
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(if repos_expanded {
                                                LucideIcon::ChevronDown
                                            } else {
                                                LucideIcon::ChevronRight
                                            })
                                            .size(icon_xs())
                                            .text_color(text_muted()),
                                        )
                                        .when(repos_expanded, |el2| {
                                            el2.child(
                                                div()
                                                    .text_size(text_badge())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child("REPOSITORIES"),
                                            )
                                        })
                                        .when(!repos_expanded, |el2| {
                                            el2.child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .truncate()
                                                    .child(SharedString::from(
                                                        active_repo.summary.name.clone(),
                                                    )),
                                            )
                                            .when(!active_tracking.is_empty(), |el3| {
                                                el3.child(
                                                    div()
                                                        .text_size(text_badge())
                                                        .text_color(accent())
                                                        .flex_shrink_0()
                                                        .child(SharedString::from(
                                                            active_tracking.clone(),
                                                        )),
                                                )
                                            })
                                        }),
                                )
                                .when(repos_expanded, |el2| {
                                    el2.child(
                                        h_flex()
                                            .gap(px(2.))
                                            .p(px(2.))
                                            .rounded(px(5.))
                                            .bg(bg_canvas())
                                            .border_1()
                                            .border_color(border_subtle())
                                            .flex_shrink_0()
                                            .items_center()
                                            .child(
                                                div()
                                                    .id("git-filter-dirty")
                                                    .px_1p5()
                                                    .rounded(px(3.))
                                                    .text_size(text_badge())
                                                    .cursor_pointer()
                                                    .when(show_dirty_only, |s| {
                                                        s.bg(bg_elevated())
                                                            .text_color(text_primary())
                                                            .font_weight(
                                                                gpui_kit::FontWeight::MEDIUM,
                                                            )
                                                    })
                                                    .when(!show_dirty_only, |s| {
                                                        s.text_color(text_muted())
                                                            .hover(|h| h.text_color(text_secondary()))
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.git_filter_dirty_only = true;
                                                        cx.notify();
                                                    }))
                                                    .child(SharedString::from(format!(
                                                        "Dirty {dirty_repo_count}"
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .id("git-filter-all")
                                                    .px_1p5()
                                                    .rounded(px(3.))
                                                    .text_size(text_badge())
                                                    .cursor_pointer()
                                                    .when(!show_dirty_only, |s| {
                                                        s.bg(bg_elevated())
                                                            .text_color(text_primary())
                                                            .font_weight(
                                                                gpui_kit::FontWeight::MEDIUM,
                                                            )
                                                    })
                                                    .when(show_dirty_only, |s| {
                                                        s.text_color(text_muted())
                                                            .hover(|h| h.text_color(text_secondary()))
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.git_filter_dirty_only = false;
                                                        cx.notify();
                                                    }))
                                                    .child(SharedString::from(format!(
                                                        "All {total_repos}"
                                                    ))),
                                            ),
                                    )
                                })
                                .when(!repos_expanded && active_total_changes > 0, |el2| {
                                    el2.child(
                                        div()
                                            .px_1p5()
                                            .rounded(px(99.))
                                            .bg(bg_surface())
                                            .text_size(text_badge())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(warning())
                                            .flex_shrink_0()
                                            .child(active_total_changes.to_string()),
                                    )
                                }),
                        )
                        .when(repos_expanded, |el2| el2.child(repo_body)),
                )
            })
            // 2. Always-Visible Branch & Pull/Push/Fetch Sync Bar (right at top — never buried!)
            .when(!self.git_conflicts.is_empty() || self.git_in_progress_op.is_some(), |el| {
                let op_name = self.git_in_progress_op.unwrap_or("conflict");
                let rr_abort = repo_root.clone();
                el.child(
                    v_flex()
                        .px_2p5()
                        .py_2()
                        .gap_1p5()
                        .bg(bg_surface())
                        .border_b_1()
                        .border_color(danger())
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(LucideIcon::ShieldAlert)
                                                .size(icon_sm())
                                                .text_color(danger()),
                                        )
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(danger())
                                                .child(SharedString::from(format!(
                                                    "{} in progress · {} conflict(s)",
                                                    op_name.to_uppercase(),
                                                    self.git_conflicts.len()
                                                ))),
                                        ),
                                )
                                .when(self.git_in_progress_op.is_some(), |r| {
                                    r.child(
                                        Button::new("git-abort-op-btn")
                                            .secondary()
                                            .small()
                                            .label(SharedString::from(format!("Abort {op_name}")))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let rr = rr_abort.clone();
                                                let rt = Arc::clone(&this.tokio_rt);
                                                cx.spawn_in(window, async move |this, cx| {
                                                    let res = rt
                                                        .spawn_blocking(move || {
                                                            abort_git_operation(&rr)
                                                        })
                                                        .await;
                                                    let _ = this.update_in(cx, |v, win, cx| {
                                                        match res {
                                                            Ok(Ok(msg)) => {
                                                                v.set_notice(msg, false, cx)
                                                            }
                                                            Ok(Err(e)) => {
                                                                v.set_notice(format!("{e}"), true, cx)
                                                            }
                                                            Err(e) => {
                                                                v.set_notice(format!("{e}"), true, cx)
                                                            }
                                                        }
                                                        v.refresh_all_repos(win, cx);
                                                    });
                                                })
                                                .detach();
                                            })),
                                    )
                                }),
                        )
                        .children(self.git_conflicts.iter().take(8).enumerate().map(|(cix, entry)| {
                            let rr_ours = repo_root.clone();
                            let rr_theirs = repo_root.clone();
                            let p_ours = entry.path.clone();
                            let p_theirs = entry.path.clone();
                            v_flex()
                                .p_1p5()
                                .gap_1()
                                .rounded(px(5.))
                                .bg(bg_canvas())
                                .border_1()
                                .border_color(border_subtle())
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(SharedString::from(entry.path.clone())),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .rounded(px(4.))
                                                .bg(bg_elevated())
                                                .text_size(text_badge())
                                                .text_color(warning())
                                                .flex_shrink_0()
                                                .child(entry.kind.label()),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .truncate()
                                                .child(SharedString::from(entry.hint.clone())),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .child(
                                                    Button::new(("cf-ours", cix))
                                                        .secondary()
                                                        .small()
                                                        .label("Ours")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                let rr = rr_ours.clone();
                                                                let rp = p_ours.clone();
                                                                let rt = Arc::clone(&this.tokio_rt);
                                                                cx.spawn_in(window, async move |this, cx| {
                                                                    let res = rt
                                                                        .spawn_blocking(move || {
                                                                            resolve_conflict_side(&rr, &rp, true)
                                                                        })
                                                                        .await;
                                                                    let _ = this.update_in(cx, |v, win, cx| {
                                                                        match res {
                                                                            Ok(Ok(())) => v.set_notice("Resolved conflict with Ours", false, cx),
                                                                            Ok(Err(e)) => v.set_notice(format!("{e}"), true, cx),
                                                                            Err(e) => v.set_notice(format!("{e}"), true, cx),
                                                                        }
                                                                        v.refresh_all_repos(win, cx);
                                                                    });
                                                                })
                                                                .detach();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new(("cf-theirs", cix))
                                                        .secondary()
                                                        .small()
                                                        .label("Theirs")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                let rr = rr_theirs.clone();
                                                                let rp = p_theirs.clone();
                                                                let rt = Arc::clone(&this.tokio_rt);
                                                                cx.spawn_in(window, async move |this, cx| {
                                                                    let res = rt
                                                                        .spawn_blocking(move || {
                                                                            resolve_conflict_side(&rr, &rp, false)
                                                                        })
                                                                        .await;
                                                                    let _ = this.update_in(cx, |v, win, cx| {
                                                                        match res {
                                                                            Ok(Ok(())) => v.set_notice("Resolved conflict with Theirs", false, cx),
                                                                            Ok(Err(e)) => v.set_notice(format!("{e}"), true, cx),
                                                                            Err(e) => v.set_notice(format!("{e}"), true, cx),
                                                                        }
                                                                        v.refresh_all_repos(win, cx);
                                                                    });
                                                                })
                                                                .detach();
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                        })),
                )
            })
            // 2. Always-Visible Branch & Pull/Push/Fetch Sync Bar (right at top — never buried!)
            .child(
                v_flex()
                    .px_2p5()
                    .py_1p5()
                    .gap_1p5()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                h_flex()
                                    .id("git-toggle-branches")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(5.))
                                    .gap_1()
                                    .items_center()
                                    .min_w_0()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(bg_elevated()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.git_branches_expanded = !this.git_branches_expanded;
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(LucideIcon::GitBranch)
                                            .size(icon_sm())
                                            .text_color(accent()),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(
                                                active_repo.summary.branch.clone(),
                                            )),
                                    )
                                    .child(
                                        Icon::new(if branches_expanded {
                                            LucideIcon::ChevronDown
                                        } else {
                                            LucideIcon::ChevronRight
                                        })
                                        .size(icon_xs())
                                        .text_color(text_muted()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(2.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(behind_cnt > 0 && ahead_cnt > 0, |el| {
                                        el.child(
                                            Button::new("git-sync-top")
                                                .secondary()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::RefreshCw)
                                                .label(SharedString::from(format!(
                                                    "Sync {behind_cnt}↓ {ahead_cnt}↑"
                                                )))
                                                .tooltip("Sync Changes (Pull --rebase & Push)")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.sync_selected_repo("sync", window, cx);
                                                })),
                                        )
                                    })
                                    .when(!(behind_cnt > 0 && ahead_cnt > 0), |el| {
                                        el.child(if behind_cnt > 0 {
                                            Button::new("git-pull")
                                                .secondary()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::ArrowDown)
                                                .label(SharedString::from(format!(
                                                    "Pull {behind_cnt}"
                                                )))
                                                .tooltip("Pull incoming commits")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.sync_selected_repo("pull", window, cx);
                                                }))
                                        } else {
                                            Button::new("git-pull")
                                                .ghost()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::ArrowDown)
                                                .tooltip("Pull")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.sync_selected_repo("pull", window, cx);
                                                }))
                                        })
                                        .child(if ahead_cnt > 0 {
                                            Button::new("git-push")
                                                .secondary()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::ArrowUp)
                                                .label(SharedString::from(format!(
                                                    "Push {ahead_cnt}"
                                                )))
                                                .tooltip("Push outgoing commits")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.sync_selected_repo("push", window, cx);
                                                }))
                                        } else {
                                            Button::new("git-push")
                                                .ghost()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::ArrowUp)
                                                .tooltip("Push")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.sync_selected_repo("push", window, cx);
                                                }))
                                        })
                                    })
                                    .child(
                                        Button::new("git-fetch")
                                            .ghost()
                                            .small()
                                            .disabled(git_busy)
                                            .icon(LucideIcon::CloudDownload)
                                            .tooltip("Fetch --all")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.sync_selected_repo("fetch", window, cx);
                                            })),
                                    )
                                    .child({
                                        let ci_color = self
                                            .pipelines_snapshot
                                            .as_ref()
                                            .and_then(|s| s.primary_pipeline())
                                            .map(|p| {
                                                crate::pipelines_modal::pipeline_status_color(
                                                    p.status,
                                                )
                                            })
                                            .unwrap_or_else(text_muted);
                                        Button::new("git-top-pipelines-btn")
                                            .ghost()
                                            .small()
                                            .icon(
                                                Icon::new(LucideIcon::Activity)
                                                    .size(icon_sm())
                                                    .text_color(ci_color),
                                            )
                                            .tooltip("View CI/CD Pipelines & Merge Requests (Ctrl+Alt+P)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_git_pipelines_modal(window, cx);
                                            }))
                                    }),
                            ),
                    )
                    .when(branches_expanded, |el| {
                        el.child(
                            v_flex()
                                .gap_1p5()
                                .pt_1()
                                .child(
                                    h_flex().gap_1().flex_wrap().children(
                                        active_repo
                                            .branches
                                            .iter()
                                            .take(12)
                                            .enumerate()
                                            .map(|(ix, br)| {
                                                let bname = br.name.clone();
                                                let rroot = repo_root.clone();
                                                Button::new(("br-chip", ix))
                                                    .small()
                                                    .with_variant(if br.is_current {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    })
                                                    .label(SharedString::from(br.name.clone()))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.checkout_repo_branch(
                                                                rroot.clone(),
                                                                bname.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                            }),
                                    ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(Input::new(&self.branch_input).small()),
                                        )
                                        .child(
                                            Button::new("git-new-branch")
                                                .secondary()
                                                .small()
                                                .icon(LucideIcon::GitBranchPlus)
                                                .label("Create")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.create_new_branch_from_input(window, cx);
                                                })),
                                        ),
                                ),
                        )
                    }),
            )
            // 2b. Friendly Inline Git Recovery Banner (VS Code / GitHub Desktop style — replaces raw stderr walls)
            .when_some(active_git_error, |el, friendly| {
                let is_warn = matches!(
                    friendly.kind,
                    GitActionErrorKind::RemoteAhead
                        | GitActionErrorKind::NoUpstream
                        | GitActionErrorKind::UncommittedChanges
                );
                let accent_col = if is_warn { warning() } else { danger() };
                let retry_action: &'static str = match friendly.action.as_str() {
                    "pull" => "pull",
                    "pull_rebase" => "pull_rebase",
                    "sync" => "sync",
                    "sync_merge" => "sync_merge",
                    "publish" => "publish",
                    "fetch" => "fetch",
                    _ => "push",
                };
                let stash_action: &'static str = if matches!(
                    friendly.action.as_str(),
                    "push" | "sync" | "sync_merge" | "stash_sync"
                ) {
                    "stash_sync"
                } else {
                    "stash_pull"
                };

                el.child(
                    v_flex()
                        .mx_2p5()
                        .mt_2()
                        .p_2()
                        .gap_1p5()
                        .rounded(px(6.))
                        .bg(bg_surface())
                        .border_1()
                        .border_color(border_subtle())
                        .border_l_2()
                        .border_color(accent_col)
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(if is_warn {
                                                LucideIcon::ShieldAlert
                                            } else {
                                                LucideIcon::CircleAlert
                                            })
                                            .size(icon_sm())
                                            .text_color(accent_col),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(text_meta())
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(text_primary())
                                                .truncate()
                                                .child(SharedString::from(friendly.title)),
                                        ),
                                )
                                .child(
                                    Button::new("git-err-dismiss")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::X).size(icon_xs()))
                                        .tooltip("Dismiss")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.git_error_banner = None;
                                            this.git_error_details_open = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(text_badge())
                                .text_color(text_secondary())
                                .child(SharedString::from(friendly.description)),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .flex_wrap()
                                .items_center()
                                .when(friendly.kind == GitActionErrorKind::RemoteAhead, |r| {
                                    r.child(
                                        Button::new("git-fix-pull-push")
                                            .primary()
                                            .small()
                                            .disabled(git_busy)
                                            .icon(LucideIcon::RefreshCw)
                                            .label("Pull & Push")
                                            .tooltip("Run git pull --rebase, then push")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.sync_selected_repo("sync", window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("git-fix-pull-rebase")
                                            .secondary()
                                            .small()
                                            .disabled(git_busy)
                                            .label("Pull (Rebase)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.sync_selected_repo("pull_rebase", window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("git-fix-pull-merge")
                                            .ghost()
                                            .small()
                                            .disabled(git_busy)
                                            .label("Pull")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.sync_selected_repo("pull", window, cx);
                                            })),
                                    )
                                })
                                .when(friendly.kind == GitActionErrorKind::NoUpstream, |r| {
                                    r.child(
                                        Button::new("git-fix-publish")
                                            .primary()
                                            .small()
                                            .disabled(git_busy)
                                            .icon(LucideIcon::Upload)
                                            .label("Publish Branch")
                                            .tooltip("git push -u origin <branch>")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.sync_selected_repo("publish", window, cx);
                                            })),
                                    )
                                })
                                .when(
                                    friendly.kind == GitActionErrorKind::UncommittedChanges,
                                    |r| {
                                        r.child(
                                            Button::new("git-fix-stash-pull")
                                                .primary()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::Archive)
                                                .label("Stash, Pull & Restore")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.sync_selected_repo(
                                                        stash_action,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    },
                                )
                                .when(friendly.kind == GitActionErrorKind::AuthFailed, |r| {
                                    r.child(
                                        Button::new("git-fix-auth-token")
                                            .primary()
                                            .small()
                                            .icon(LucideIcon::KeyRound)
                                            .label("Git / CI Token")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.pipeline_token_panel_open = true;
                                                this.open_git_pipelines_modal(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("git-fix-retry-auth")
                                            .secondary()
                                            .small()
                                            .disabled(git_busy)
                                            .label("Retry")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.sync_selected_repo(retry_action, window, cx);
                                            })),
                                    )
                                })
                                .when(
                                    matches!(
                                        friendly.kind,
                                        GitActionErrorKind::NetworkError
                                            | GitActionErrorKind::Other
                                    ),
                                    |r| {
                                        r.child(
                                            Button::new("git-fix-retry")
                                                .secondary()
                                                .small()
                                                .disabled(git_busy)
                                                .icon(LucideIcon::RefreshCw)
                                                .label("Retry")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.sync_selected_repo(
                                                        retry_action,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    },
                                )
                                .child(
                                    Button::new("git-err-toggle-raw")
                                        .ghost()
                                        .small()
                                        .label(if git_error_details_open {
                                            "Hide log"
                                        } else {
                                            "Git log"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.git_error_details_open =
                                                !this.git_error_details_open;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(git_error_details_open, |r| {
                            r.child(
                                div()
                                    .w_full()
                                    .p_1p5()
                                    .rounded(px(4.))
                                    .bg(bg_canvas())
                                    .border_1()
                                    .border_color(border_subtle())
                                    .font_family(mono_font_family())
                                    .text_size(text_badge())
                                    .text_color(text_muted())
                                    .child(SharedString::from(friendly.raw_details)),
                            )
                        }),
                )
            })
            // 3. Familiar Bordered Commit Composer (clearly visible input box + VS Code smart Commit/Sync CTA)
            .child(
                v_flex()
                    .px_2p5()
                    .py_2()
                    .gap_1p5()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        div()
                            .w_full()
                            .rounded(px(6.))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_strong())
                            .px_2()
                            .py_1()
                            .child(
                                Textarea::new(&self.commit_input)
                                    .appearance(false)
                                    .bordered(false),
                            ),
                    )
                    .when(ai_generating, |el| {
                        el.child(
                            div()
                                .text_size(text_badge())
                                .text_color(accent())
                                .truncate()
                                .child("Generating commit message..."),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Button::new("git-commit-btn")
                                        .primary()
                                        .small()
                                        .w_full()
                                        .disabled(primary_cta_disabled)
                                        .icon(primary_cta_icon)
                                        .label(SharedString::from(primary_cta_label))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if primary_cta_action == "commit" {
                                                this.commit_selected_repo(false, window, cx);
                                            } else {
                                                this.sync_selected_repo(
                                                    primary_cta_action,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        })),
                                ),
                            )
                            .child(
                                Button::new("git-commit-push-btn")
                                    .secondary()
                                    .small()
                                    .disabled(git_busy)
                                    .tooltip("Commit & Push")
                                    .icon(LucideIcon::Upload)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_selected_repo(true, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("git-amend-toggle")
                                    .small()
                                    .with_variant(if git_amend {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Ghost
                                    })
                                    .icon(
                                        Icon::new(LucideIcon::GitCommitHorizontal)
                                            .size(icon_sm())
                                            .text_color(if git_amend {
                                                accent()
                                            } else {
                                                text_muted()
                                            }),
                                    )
                                    .tooltip(if git_amend {
                                        "Amend Previous Commit (On)"
                                    } else {
                                        "Amend Previous Commit"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.git_amend = !this.git_amend;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("git-ai-gen")
                                    .ghost()
                                    .small()
                                    .loading(ai_generating)
                                    .icon(
                                        Icon::new(LucideIcon::Sparkles)
                                            .size(icon_sm())
                                            .text_color(if ai_generating {
                                                accent()
                                            } else {
                                                text_muted()
                                            }),
                                    )
                                    .tooltip("Generate Commit Message with AI (Ctrl+Alt+G)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.generate_ai_commit_for_selected_repo(window, cx);
                                    })),
                            ),
                    ),
            )
            // 4. Primary Scrollable Area: Staged Changes, Changes, Commits & Stashes
            .child(
                div()
                    .id("git-active-repo-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .child(
                                v_flex()
                                    .pl_2()
                                    .pr_3p5()
                                    .py_2()
                                    .gap_2p5()
                                    .when(!active_repo.staged.is_empty(), |el| {
                                        el.child(self.render_change_group(
                                            "STAGED CHANGES",
                                            true,
                                            self.git_staged_expanded,
                                            &repo_root,
                                            &active_repo.staged,
                                            cx,
                                        ))
                                    })
                                    .child(self.render_change_group(
                                        "CHANGES",
                                        false,
                                        self.git_changes_expanded,
                                        &repo_root,
                                        &active_repo.unstaged,
                                        cx,
                                    )),
                            )
                            // Collapsible Recent Commits
                            .child(
                                v_flex()
                                    .pl_2()
                                    .pr_3p5()
                                    .py_2()
                                    .gap_1()
                                    .border_t_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .id("git-toggle-commits")
                                            .px_1()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.git_commits_expanded =
                                                    !this.git_commits_expanded;
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if commits_expanded {
                                                            LucideIcon::ChevronDown
                                                        } else {
                                                            LucideIcon::ChevronRight
                                                        })
                                                        .size(icon_xs())
                                                        .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_badge())
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(text_muted())
                                                            .child("COMMITS"),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .rounded(px(99.))
                                                            .bg(bg_surface())
                                                            .text_size(text_badge())
                                                            .text_color(text_muted())
                                                            .child(
                                                                active_repo
                                                                    .recent_commits
                                                                    .len()
                                                                    .to_string(),
                                                            ),
                                                    ),
                                            ),
                                    )
                                    .when(commits_expanded, |el| {
                                        el.children(active_repo.recent_commits.iter().enumerate().map(
                                            |(c_ix, c)| {
                                                let commit_entry = c.clone();
                                                let rroot = repo_root.clone();
                                                let sha = c.short_id.clone();
                                                let rel_time = format_relative_time(c.timestamp);
                                                let is_merge = c.is_merge;

                                                h_flex()
                                                    .id(("git-commit-row", c_ix))
                                                    .px_1p5()
                                                    .py_1()
                                                    .rounded(px(5.))
                                                    .gap_2()
                                                    .items_start()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_commit_diff_tab(
                                                                rroot.clone(),
                                                                commit_entry.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        div().pt(px(5.)).flex_shrink_0().child(
                                                            if is_merge {
                                                                div()
                                                                    .w(px(7.))
                                                                    .h(px(7.))
                                                                    .rounded(px(99.))
                                                                    .border_1()
                                                                    .border_color(text_muted())
                                                            } else {
                                                                div()
                                                                    .w(px(7.))
                                                                    .h(px(7.))
                                                                    .rounded(px(99.))
                                                                    .bg(accent())
                                                            },
                                                        ),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap(px(1.))
                                                            .child(
                                                                div()
                                                                    .text_size(text_body())
                                                                    .font_weight(if is_merge {
                                                                        gpui_kit::FontWeight::NORMAL
                                                                    } else {
                                                                        gpui_kit::FontWeight::MEDIUM
                                                                    })
                                                                    .text_color(if is_merge {
                                                                        text_secondary()
                                                                    } else {
                                                                        text_primary()
                                                                    })
                                                                    .truncate()
                                                                    .child(SharedString::from(
                                                                        c.summary.clone(),
                                                                    )),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap_1()
                                                                    .min_w_0()
                                                                    .child(
                                                                        div()
                                                                            .text_size(text_badge())
                                                                            .text_color(
                                                                                text_muted(),
                                                                            )
                                                                            .truncate()
                                                                            .child(
                                                                                SharedString::from(
                                                                                    c.author
                                                                                        .clone(),
                                                                                ),
                                                                            ),
                                                                    )
                                                                    .when(
                                                                        !rel_time.is_empty(),
                                                                        |el| {
                                                                            el.child(
                                                                                div()
                                                                                    .text_size(
                                                                                        text_badge(),
                                                                                    )
                                                                                    .text_color(
                                                                                        text_muted(),
                                                                                    )
                                                                                    .flex_shrink_0()
                                                                                    .child(
                                                                                        SharedString::from(
                                                                                            format!(
                                                                                                "· {rel_time}"
                                                                                            ),
                                                                                        ),
                                                                                    ),
                                                                            )
                                                                        },
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .font_family(
                                                                                mono_font_family(),
                                                                            )
                                                                            .text_size(text_badge())
                                                                            .text_color(
                                                                                text_muted(),
                                                                            )
                                                                            .flex_shrink_0()
                                                                            .child(
                                                                                SharedString::from(
                                                                                    format!(
                                                                                        "· {}",
                                                                                        c.short_id
                                                                                    ),
                                                                                ),
                                                                            ),
                                                                    ),
                                                            ),
                                                    )
                                                    .child(
                                                        Button::new(("git-copy-sha", c_ix))
                                                            .ghost()
                                                            .small()
                                                            .icon(LucideIcon::Copy)
                                                            .tooltip("Copy Commit Hash")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    cx.write_to_clipboard(
                                                                        ClipboardItem::new_string(
                                                                            sha.clone(),
                                                                        ),
                                                                    );
                                                                    this.set_notice(
                                                                        format!("Copied {sha}"),
                                                                        false,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                            },
                                        ))
                                    }),
                            )
                            // Collapsible Stashes
                            .child(
                                v_flex()
                                    .pl_2()
                                    .pr_3p5()
                                    .pt_2()
                                    .pb_6()
                                    .gap_1p5()
                                    .border_t_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .id("git-toggle-stashes")
                                            .px_1()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.git_stashes_expanded =
                                                    !this.git_stashes_expanded;
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if stashes_expanded {
                                                            LucideIcon::ChevronDown
                                                        } else {
                                                            LucideIcon::ChevronRight
                                                        })
                                                        .size(icon_xs())
                                                        .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_badge())
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(text_muted())
                                                            .child("STASHES"),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .rounded(px(99.))
                                                            .bg(bg_surface())
                                                            .text_size(text_badge())
                                                            .text_color(text_muted())
                                                            .child(
                                                                active_repo
                                                                    .stashes
                                                                    .len()
                                                                    .to_string(),
                                                            ),
                                                    ),
                                            ),
                                    )
                                    .when(stashes_expanded, |el| {
                                        let rroot = repo_root.clone();
                                        el.child(
                                            v_flex()
                                                .gap_1p5()
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            div().flex_1().min_w_0().child(
                                                                Input::new(
                                                                    &self.stash_message_input,
                                                                )
                                                                .small(),
                                                            ),
                                                        )
                                                        .child(
                                                            Button::new("git-stash-push")
                                                                .secondary()
                                                                .small()
                                                                .disabled(git_busy)
                                                                .label("Stash")
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.stash_push_repo(
                                                                            rroot.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                        ),
                                                )
                                                .children(active_repo.stashes.iter().enumerate().map(
                                                    |(six, st)| {
                                                        let r_pop = repo_root.clone();
                                                        let r_apply = repo_root.clone();
                                                        let r_drop = repo_root.clone();
                                                        let idx = st.index;
                                                        h_flex()
                                                            .id(("stash-row", six))
                                                            .px_1p5()
                                                            .py_1()
                                                            .rounded(px(4.))
                                                            .gap_1()
                                                            .items_center()
                                                            .justify_between()
                                                            .bg(bg_surface())
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .text_size(text_body())
                                                                    .text_color(text_primary())
                                                                    .truncate()
                                                                    .child(SharedString::from(
                                                                        format!(
                                                                            "{}: {}",
                                                                            st.reference,
                                                                            st.message
                                                                        ),
                                                                    )),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .gap_1()
                                                                    .flex_shrink_0()
                                                                    .child(
                                                                        Button::new((
                                                                            "stash-pop",
                                                                            six,
                                                                        ))
                                                                        .secondary()
                                                                        .small()
                                                                        .label("Pop")
                                                                        .on_click(cx.listener(
                                                                            move |this, _, window, cx| {
                                                                                this.stash_action_repo(
                                                                                    r_pop.clone(),
                                                                                    "pop",
                                                                                    idx,
                                                                                    window,
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        )),
                                                                    )
                                                                    .child(
                                                                        Button::new((
                                                                            "stash-apply",
                                                                            six,
                                                                        ))
                                                                        .ghost()
                                                                        .small()
                                                                        .label("Apply")
                                                                        .on_click(cx.listener(
                                                                            move |this, _, window, cx| {
                                                                                this.stash_action_repo(
                                                                                    r_apply.clone(),
                                                                                    "apply",
                                                                                    idx,
                                                                                    window,
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        )),
                                                                    )
                                                                    .child(
                                                                        Button::new((
                                                                            "stash-drop",
                                                                            six,
                                                                        ))
                                                                        .ghost()
                                                                        .small()
                                                                        .icon(
                                                                            Icon::new(
                                                                                LucideIcon::Trash,
                                                                            )
                                                                            .size(icon_xs()),
                                                                        )
                                                                        .on_click(cx.listener(
                                                                            move |this, _, window, cx| {
                                                                                this.stash_action_repo(
                                                                                    r_drop.clone(),
                                                                                    "drop",
                                                                                    idx,
                                                                                    window,
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        )),
                                                                    ),
                                                            )
                                                    },
                                                )),
                                        )
                                    }),
                            )
                            // Visual Git Graph (Commit Lanes, Cherry-pick, Revert, Copy SHA)
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .id("git-toggle-graph")
                                            .h(rems(1.8))
                                            .px_1()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .rounded(px(4.))
                                            .hover(|s| s.bg(bg_elevated()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.git_graph_open = !this.git_graph_open;
                                                if this.git_graph_open {
                                                    this.refresh_active_repo_conflicts_and_graph(cx);
                                                }
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if self.git_graph_open {
                                                            LucideIcon::ChevronDown
                                                        } else {
                                                            LucideIcon::ChevronRight
                                                        })
                                                        .size(icon_xs())
                                                        .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_badge())
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(text_muted())
                                                            .child("GIT GRAPH"),
                                                    )
                                                    .when(!self.git_graph_commits.is_empty(), |r| {
                                                        r.child(
                                                            div()
                                                                .px_1p5()
                                                                .rounded(px(99.))
                                                                .bg(bg_surface())
                                                                .text_size(text_badge())
                                                                .text_color(text_secondary())
                                                                .child(
                                                                    self.git_graph_commits
                                                                        .len()
                                                                        .to_string(),
                                                                ),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .when(self.git_graph_open, |el| {
                                        el.child(
                                            v_flex()
                                                .gap_1()
                                                .when(self.git_graph_commits.is_empty(), |c| {
                                                    c.child(
                                                        div()
                                                            .px_2()
                                                            .py_1()
                                                            .text_size(text_meta())
                                                            .text_color(text_muted())
                                                            .child("Loading commit graph..."),
                                                    )
                                                })
                                                .children(self.git_graph_commits.iter().take(40).enumerate().map(
                                                    |(gix, gc)| {
                                                        let rr_cp = repo_root.clone();
                                                        let rr_rv = repo_root.clone();
                                                        let hash_cp = gc.hash.clone();
                                                        let hash_rv = gc.hash.clone();
                                                        let hash_copy = gc.hash.clone();
                                                        let short_cp = gc.short_hash.clone();
                                                        let short_rv = gc.short_hash.clone();
                                                        let short_lbl = gc.short_hash.clone();
                                                        v_flex()
                                                            .px_1p5()
                                                            .py_1()
                                                            .gap_0p5()
                                                            .rounded(px(5.))
                                                            .bg(bg_surface())
                                                            .child(
                                                                h_flex()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .min_w_0()
                                                                    .child(
                                                                        div()
                                                                            .font_family(mono_font_family())
                                                                            .text_size(text_badge())
                                                                            .text_color(accent())
                                                                            .flex_shrink_0()
                                                                            .child(SharedString::from(
                                                                                gc.graph_prefix.clone(),
                                                                            )),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .text_size(text_meta())
                                                                            .text_color(text_primary())
                                                                            .truncate()
                                                                            .child(SharedString::from(
                                                                                gc.subject.clone(),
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
                                                                            .min_w_0()
                                                                            .flex_wrap()
                                                                            .child(
                                                                                div()
                                                                                    .id(("gc-sha", gix))
                                                                                    .cursor_pointer()
                                                                                    .font_family(mono_font_family())
                                                                                    .text_size(text_badge())
                                                                                    .text_color(text_muted())
                                                                                    .hover(|s| s.text_color(accent()))
                                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                                        cx.write_to_clipboard(ClipboardItem::new_string(hash_copy.clone()));
                                                                                        this.set_notice(format!("Copied SHA {short_lbl}"), false, cx);
                                                                                    }))
                                                                                    .child(SharedString::from(gc.short_hash.clone())),
                                                                            )
                                                                            .children(gc.refs.iter().take(2).map(|rf| {
                                                                                div()
                                                                                    .px_1()
                                                                                    .rounded(px(3.))
                                                                                    .bg(accent_bg())
                                                                                    .text_size(text_badge())
                                                                                    .text_color(accent())
                                                                                    .child(SharedString::from(rf.clone()))
                                                                            }))
                                                                            .child(
                                                                                div()
                                                                                    .text_size(text_badge())
                                                                                    .text_color(text_muted())
                                                                                    .child(SharedString::from(
                                                                                        format_relative_time(gc.timestamp),
                                                                                    )),
                                                                            ),
                                                                    )
                                                                    .child(
                                                                        h_flex()
                                                                            .gap_0p5()
                                                                            .flex_shrink_0()
                                                                            .child(
                                                                                Button::new(("gc-cp", gix))
                                                                                    .ghost()
                                                                                    .small()
                                                                                    .label("Pick")
                                                                                    .tooltip("Cherry-pick commit onto current branch")
                                                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                                                        this.run_git_graph_commit_action(
                                                                                            rr_cp.clone(),
                                                                                            hash_cp.clone(),
                                                                                            short_cp.clone(),
                                                                                            false,
                                                                                            window,
                                                                                            cx,
                                                                                        );
                                                                                    })),
                                                                            )
                                                                            .child(
                                                                                Button::new(("gc-rv", gix))
                                                                                    .ghost()
                                                                                    .small()
                                                                                    .label("Rev")
                                                                                    .tooltip("Revert commit (--no-edit)")
                                                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                                                        this.run_git_graph_commit_action(
                                                                                            rr_rv.clone(),
                                                                                            hash_rv.clone(),
                                                                                            short_rv.clone(),
                                                                                            true,
                                                                                            window,
                                                                                            cx,
                                                                                        );
                                                                                    })),
                                                                            ),
                                                                    ),
                                                            )
                                                    },
                                                )),
                                        )
                                    }),
                            )
                            // PR CI Checks & GitHub Issues (1-Click Fix CI & Issue -> Worktree Task)
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .id("git-toggle-ci-issues")
                                            .h(rems(1.8))
                                            .px_1()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .rounded(px(4.))
                                            .hover(|s| s.bg(bg_elevated()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.git_issues_expanded = !this.git_issues_expanded;
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if self.git_issues_expanded {
                                                            LucideIcon::ChevronDown
                                                        } else {
                                                            LucideIcon::ChevronRight
                                                        })
                                                        .size(icon_xs())
                                                        .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_badge())
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(text_muted())
                                                            .child("PIPELINES, MR & CI"),
                                                    ),
                                            ),
                                    )
                                    .when(self.git_issues_expanded, |el| {
                                        let snap_summary = self.pipelines_snapshot.as_ref();
                                        let primary_p = snap_summary.and_then(|s| s.primary_pipeline());
                                        let active_mr = snap_summary.and_then(|s| s.current_branch_mr());
                                        el.child(
                                            v_flex()
                                                .gap_1p5()
                                                .child(
                                                    v_flex()
                                                        .p_2()
                                                        .gap_1p5()
                                                        .rounded(px(6.))
                                                        .bg(bg_surface())
                                                        .border_1()
                                                        .border_color(border_subtle())
                                                        .when_some(active_mr, |c, mr| {
                                                            c.child(
                                                                h_flex()
                                                                    .gap_1()
                                                                    .items_center()
                                                                    .child(
                                                                        div()
                                                                            .px_1()
                                                                            .rounded(px(3.))
                                                                            .bg(bg_elevated())
                                                                            .text_size(text_badge())
                                                                            .text_color(success())
                                                                            .child(format!("!{}", mr.iid)),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .text_size(text_meta())
                                                                            .text_color(text_primary())
                                                                            .truncate()
                                                                            .child(SharedString::from(
                                                                                mr.title.clone(),
                                                                            )),
                                                                    ),
                                                            )
                                                        })
                                                        .when_some(primary_p, |c, p| {
                                                            let col = crate::pipelines_modal::pipeline_status_color(p.status);
                                                            c.child(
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
                                                                                    .w(px(7.))
                                                                                    .h(px(7.))
                                                                                    .rounded(px(99.))
                                                                                    .bg(col),
                                                                            )
                                                                            .child(
                                                                                div()
                                                                                    .text_size(text_meta())
                                                                                    .text_color(text_primary())
                                                                                    .child(SharedString::from(format!(
                                                                                        "Pipeline {} · {}",
                                                                                        p.display_number(),
                                                                                        p.status.label()
                                                                                    ))),
                                                                            ),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .font_family(mono_font_family())
                                                                            .text_size(text_badge())
                                                                            .text_color(text_muted())
                                                                            .child(SharedString::from(
                                                                                p.short_sha.clone(),
                                                                            )),
                                                                    ),
                                                            )
                                                        })
                                                        .child(
                                                            Button::new("git-open-pipelines-modal")
                                                                .primary()
                                                                .small()
                                                                .icon(LucideIcon::Activity)
                                                                .label("Open Pipelines & Logs (Ctrl+Alt+P)")
                                                                .on_click(cx.listener(|this, _, window, cx| {
                                                                    this.open_git_pipelines_modal(window, cx);
                                                                })),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .child(
                                                            Button::new("git-pr-checks-btn")
                                                                .secondary()
                                                                .small()
                                                                .loading(self.pr_checks_loading)
                                                                .label("Check PR CI")
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.refresh_active_repo_pr_checks(cx);
                                                                })),
                                                        )
                                                        .child(
                                                            Button::new("git-load-issues-btn")
                                                                .secondary()
                                                                .small()
                                                                .loading(self.github_issues_loading)
                                                                .label("Load Issues")
                                                                .on_click(cx.listener(|this, _, _, cx| {
                                                                    this.refresh_github_issues(false, cx);
                                                                })),
                                                        ),
                                                )
                                                .when_some(self.pr_checks_report.clone(), |col, report| {
                                                    let fail_prompt = report.format_failure_prompt();
                                                    col.child(
                                                        v_flex()
                                                            .p_2()
                                                            .gap_1()
                                                            .rounded(px(5.))
                                                            .bg(bg_surface())
                                                            .border_1()
                                                            .border_color(if report.failing_count > 0 {
                                                                danger()
                                                            } else {
                                                                border_subtle()
                                                            })
                                                            .child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .justify_between()
                                                                    .child(
                                                                        div()
                                                                            .text_size(text_meta())
                                                                            .text_color(if report.failing_count > 0 {
                                                                                danger()
                                                                            } else {
                                                                                success()
                                                                            })
                                                                            .child(SharedString::from(format!(
                                                                                "{} pass · {} fail · {} pending",
                                                                                report.passing_count,
                                                                                report.failing_count,
                                                                                report.pending_count
                                                                            ))),
                                                                    )
                                                                    .when(report.failing_count > 0, |r| {
                                                                        r.child(
                                                                            Button::new("git-fix-ci-agent")
                                                                                .primary()
                                                                                .small()
                                                                                .icon(LucideIcon::Sparkles)
                                                                                .label("Fix CI")
                                                                                .on_click(cx.listener(
                                                                                    move |this, _, window, cx| {
                                                                                        this.launch_agent_task_from_ide(
                                                                                            fail_prompt.clone(),
                                                                                            false,
                                                                                            window,
                                                                                            cx,
                                                                                        );
                                                                                    },
                                                                                )),
                                                                        )
                                                                    }),
                                                            )
                                                            .children(report.checks.iter().take(8).map(|chk| {
                                                                let col_txt = match chk.bucket.as_str() {
                                                                    "pass" | "skipping" => success(),
                                                                    "fail" | "cancel" => danger(),
                                                                    _ => warning(),
                                                                };
                                                                h_flex()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .child(
                                                                        div()
                                                                            .text_size(text_badge())
                                                                            .text_color(col_txt)
                                                                            .child(SharedString::from(
                                                                                chk.bucket.to_uppercase(),
                                                                            )),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_size(text_meta())
                                                                            .text_color(text_primary())
                                                                            .truncate()
                                                                            .child(SharedString::from(
                                                                                chk.name.clone(),
                                                                            )),
                                                                    )
                                                            })),
                                                    )
                                                })
                                                .children(self.github_issues.iter().take(10).enumerate().map(
                                                    |(iix, iss)| {
                                                        let prompt = format!(
                                                            "Fix GitHub Issue #{}: {}\n\nIssue URL: {}\n\nDetails:\n{}",
                                                            iss.number, iss.title, iss.url, iss.body_preview
                                                        );
                                                        h_flex()
                                                            .px_2()
                                                            .py_1()
                                                            .rounded(px(5.))
                                                            .bg(bg_surface())
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .text_size(text_meta())
                                                                    .text_color(text_primary())
                                                                    .truncate()
                                                                    .child(SharedString::from(format!(
                                                                        "#{} {}",
                                                                        iss.number, iss.title
                                                                    ))),
                                                            )
                                                            .child(
                                                                Button::new(("git-iss-work", iix))
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(LucideIcon::Play)
                                                                    .tooltip("Start isolated worktree agent task for this issue")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.launch_agent_task_from_ide(
                                                                                prompt.clone(),
                                                                                true,
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                            )
                                                    },
                                                )),
                                        )
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_change_group(
        &self,
        title: &'static str,
        staged: bool,
        expanded: bool,
        repo_root: &PathBuf,
        files: &[ChangedFile],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = files.len();
        let root_for_all = repo_root.clone();
        let active_diff_target = self
            .focused_tab_index()
            .and_then(|ix| self.tabs.get(ix))
            .and_then(|tab| match tab {
                OpenTab::Diff {
                    repo_root: r,
                    rel_path,
                    staged: s,
                    ..
                } => Some((r.clone(), rel_path.clone(), *s)),
                _ => None,
            });

        let body_children: Vec<AnyElement> = if !expanded {
            Vec::new()
        } else if files.is_empty() {
            vec![div()
                .text_size(text_meta())
                .text_color(text_muted())
                .px_2()
                .py_1()
                .child("Working tree clean")
                .into_any_element()]
        } else if self.git_tree_view {
            let grouped = group_changed_files_by_dir(files);
            let mut out = Vec::new();
            for (dir_ix, (dir_key, indices)) in grouped.into_iter().enumerate() {
                if dir_key.is_empty() {
                    for ix in indices {
                        out.push(self.render_git_file_row(
                            ix,
                            &files[ix],
                            staged,
                            false,
                            false,
                            repo_root,
                            active_diff_target.as_ref(),
                            cx,
                        ));
                    }
                    continue;
                }
                let collapse_key = format!("{}:{dir_key}", if staged { "s" } else { "u" });
                let is_dir_collapsed = self.git_collapsed_dirs.contains(&collapse_key);
                let dir_display = format_compact_dir(&dir_key);
                let folder_count = indices.len();
                let key_toggle = collapse_key.clone();

                out.push(
                    h_flex()
                        .id((if staged { "staged-dir" } else { "unstaged-dir" }, dir_ix))
                        .w_full()
                        .h(rems(1.75))
                        .px_1p5()
                        .rounded(px(5.))
                        .gap_1p5()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(bg_elevated()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.git_collapsed_dirs.remove(&key_toggle) {
                                this.git_collapsed_dirs.insert(key_toggle.clone());
                            }
                            cx.notify();
                        }))
                        .child(
                            Icon::new(if is_dir_collapsed {
                                LucideIcon::ChevronRight
                            } else {
                                LucideIcon::ChevronDown
                            })
                            .size(icon_xs())
                            .text_color(text_muted()),
                        )
                        .child(
                            Icon::new(if is_dir_collapsed {
                                LucideIcon::Folder
                            } else {
                                LucideIcon::FolderOpen
                            })
                            .size(icon_sm())
                            .text_color(text_muted()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(text_meta())
                                .text_color(text_secondary())
                                .truncate()
                                .child(SharedString::from(dir_display)),
                        )
                        .child(
                            div()
                                .text_size(text_badge())
                                .text_color(text_muted())
                                .flex_shrink_0()
                                .child(folder_count.to_string()),
                        )
                        .into_any_element(),
                );

                if !is_dir_collapsed {
                    for ix in indices {
                        out.push(self.render_git_file_row(
                            ix,
                            &files[ix],
                            staged,
                            true,
                            false,
                            repo_root,
                            active_diff_target.as_ref(),
                            cx,
                        ));
                    }
                }
            }
            out
        } else {
            files
                .iter()
                .enumerate()
                .map(|(ix, file)| {
                    self.render_git_file_row(
                        ix,
                        file,
                        staged,
                        false,
                        true,
                        repo_root,
                        active_diff_target.as_ref(),
                        cx,
                    )
                })
                .collect()
        };

        v_flex()
            .gap(px(1.))
            .child(
                h_flex()
                    .h(rems(1.85))
                    .px_1()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .id(if staged {
                                "git-toggle-staged"
                            } else {
                                "git-toggle-changes"
                            })
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if staged {
                                    this.git_staged_expanded = !this.git_staged_expanded;
                                } else {
                                    this.git_changes_expanded = !this.git_changes_expanded;
                                }
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if expanded {
                                    LucideIcon::ChevronDown
                                } else {
                                    LucideIcon::ChevronRight
                                })
                                .size(icon_xs())
                                .text_color(text_muted()),
                            )
                            .child(
                                div()
                                    .text_size(text_badge())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_muted())
                                    .truncate()
                                    .child(title),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .rounded(px(99.))
                                    .bg(bg_surface())
                                    .text_size(text_badge())
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(text_secondary())
                                    .flex_shrink_0()
                                    .child(count.to_string()),
                            ),
                    )
                    .when(count > 0, |el| {
                        el.child(
                            Button::new(if staged { "git-unstage-all" } else { "git-stage-all" })
                                .ghost()
                                .small()
                                .icon(if staged {
                                    LucideIcon::Minus
                                } else {
                                    LucideIcon::Plus
                                })
                                .label(if staged { "Unstage" } else { "Stage All" })
                                .tooltip(if staged {
                                    "Unstage All Changes"
                                } else {
                                    "Stage All Changes"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.git_hovered_file = None;
                                    this.stage_or_unstage_all(
                                        root_for_all.clone(),
                                        !staged,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    }),
            )
            .children(body_children)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_git_file_row(
        &self,
        ix: usize,
        file: &ChangedFile,
        staged: bool,
        indented_in_tree: bool,
        show_inline_parent: bool,
        repo_root: &PathBuf,
        active_diff_target: Option<&(PathBuf, String, bool)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let root_click = repo_root.clone();
        let root_rclick = repo_root.clone();
        let root_open = repo_root.clone();
        let root_act = repo_root.clone();
        let root_discard = repo_root.clone();
        let rel = file.path.clone();
        let rel_rclick = file.path.clone();
        let rel_hover = file.path.clone();
        let rel_open = file.path.clone();
        let rel_act = file.path.clone();
        let rel_discard = file.path.clone();
        let rel_ours = file.path.clone();
        let rel_theirs = file.path.clone();
        let root_ours = repo_root.clone();
        let root_theirs = repo_root.clone();
        let untracked = file.status == FileStatus::Untracked;
        let is_conflicted = file.status == FileStatus::Conflicted;
        let status_letter = git_status_letter(file.status);
        let badge_color = git_status_color(file.status);
        let (file_name, dir_part) = split_file_and_dir(&file.path);
        let (file_icon, file_icon_color) = file_icon_and_color(file_name);
        let file_name_owned = file_name.to_string();
        let short_parent = if show_inline_parent {
            immediate_parent_folder(dir_part).to_string()
        } else {
            String::new()
        };
        let is_active_diff = active_diff_target
            .is_some_and(|(r, p, s)| r == repo_root && p == &file.path && *s == staged);
        let is_hovered = self
            .git_hovered_file
            .as_ref()
            .is_some_and(|(s, p)| *s == staged && p == &file.path);

        let row_id = if staged {
            ("staged-file", ix)
        } else {
            ("unstaged-file", ix)
        };
        let open_id = if staged {
            ("staged-open", ix)
        } else {
            ("unstaged-open", ix)
        };
        let act_id = if staged {
            ("unstage-btn", ix)
        } else {
            ("stage-btn", ix)
        };

        let main_row = h_flex()
            .id(row_id)
            .relative()
            .w_full()
            .h(rems(1.75))
            .px_1p5()
            .rounded(px(5.))
            .gap_1p5()
            .items_center()
            .cursor_pointer()
            .bg(if is_active_diff || is_hovered {
                bg_elevated()
            } else {
                bg_sidebar()
            })
            .hover(|s| s.bg(bg_elevated()))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                let key = (staged, rel_hover.clone());
                if *hovered {
                    if this.git_hovered_file.as_ref() != Some(&key) {
                        this.git_hovered_file = Some(key);
                        cx.notify();
                    }
                } else if this.git_hovered_file.as_ref() == Some(&key) {
                    this.git_hovered_file = None;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_context_menu(
                        ev.position,
                        ContextMenuTarget::GitFile {
                            repo_root: root_rclick.clone(),
                            rel_path: rel_rclick.clone(),
                            staged,
                            untracked,
                        },
                        cx,
                    );
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_diff_tab(
                    root_click.clone(),
                    rel.clone(),
                    staged,
                    untracked,
                    window,
                    cx,
                );
            }))
            .when(is_active_diff, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(4.))
                        .bottom(px(4.))
                        .w(px(2.))
                        .rounded_r(px(2.))
                        .bg(accent()),
                )
            })
            .when(indented_in_tree, |el| {
                el.child(
                    div()
                        .w(px(14.))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(div().w(px(1.)).h_full().bg(border_subtle())),
                )
            })
            .child(
                Icon::new(file_icon)
                    .size(icon_sm())
                    .text_color(file_icon_color),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1p5()
                    .items_baseline()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(text_body())
                            .font_weight(if is_active_diff {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if is_active_diff {
                                text_primary()
                            } else if !staged {
                                text_primary()
                            } else {
                                text_secondary()
                            })
                            .truncate()
                            .child(SharedString::from(file_name_owned)),
                    )
                    .when(!short_parent.is_empty() && !is_hovered, |el| {
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(text_badge())
                                .text_color(text_muted())
                                .truncate()
                                .child(SharedString::from(short_parent)),
                        )
                    }),
            )
            // Crash-safe hover quick-actions (`on_hover` state mount, never `hidden + group_hover`)
            .when(is_hovered, |el| {
                el.child(
                    h_flex()
                        .items_center()
                        .gap(px(1.))
                        .flex_shrink_0()
                        .child(
                            Button::new(open_id)
                                .ghost()
                                .small()
                                .tooltip("Open File")
                                .icon(LucideIcon::FileCode)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_file_in_tab(
                                        root_open.join(&rel_open),
                                        None,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .when(!staged, |el2| {
                            el2.child(
                                Button::new(("discard-btn", ix))
                                    .ghost()
                                    .small()
                                    .tooltip(if untracked {
                                        "Delete Untracked File"
                                    } else {
                                        "Discard Changes"
                                    })
                                    .icon(LucideIcon::RotateCcw)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.pending_confirm =
                                            Some(PendingConfirm::DiscardGitFile {
                                                repo_root: root_discard.clone(),
                                                rel_path: rel_discard.clone(),
                                                is_untracked: untracked,
                                            });
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            Button::new(act_id)
                                .ghost()
                                .small()
                                .tooltip(if staged {
                                    "Unstage Changes"
                                } else {
                                    "Stage Changes"
                                })
                                .icon(if staged {
                                    LucideIcon::Minus
                                } else {
                                    LucideIcon::Plus
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.git_hovered_file = None;
                                    this.stage_or_unstage_file(
                                        root_act.clone(),
                                        rel_act.clone(),
                                        !staged,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
            })
            .child(
                div()
                    .w(px(14.))
                    .flex_shrink_0()
                    .text_right()
                    .text_size(text_badge())
                    .font_weight(gpui_kit::FontWeight::BOLD)
                    .text_color(badge_color)
                    .child(status_letter),
            );

        if is_conflicted {
            v_flex()
                .gap_1()
                .child(main_row)
                .child(
                    h_flex()
                        .pl_6()
                        .pb_1()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new(("ours-btn", ix))
                                .secondary()
                                .small()
                                .label("Use Ours")
                                .tooltip("Resolve conflict using current branch (--ours)")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.resolve_repo_conflict(
                                        root_ours.clone(),
                                        rel_ours.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(("theirs-btn", ix))
                                .secondary()
                                .small()
                                .label("Use Theirs")
                                .tooltip("Resolve conflict using incoming branch (--theirs)")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.resolve_repo_conflict(
                                        root_theirs.clone(),
                                        rel_theirs.clone(),
                                        false,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
                .into_any_element()
        } else {
            main_row.into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_deep_directory_paths_without_losing_tail_context() {
        assert_eq!(format_compact_dir(""), "");
        assert_eq!(format_compact_dir("docs/architecture"), "docs/architecture");
        assert_eq!(
            format_compact_dir("src/features/admin/surveys/components"),
            "…/surveys/components"
        );
        assert_eq!(format_compact_dir("src/components"), "src/components");
    }

    #[test]
    fn groups_changed_files_by_directory_with_root_first() {
        let mk = |path: &str| ChangedFile {
            path: path.to_string(),
            status: FileStatus::Modified,
        };
        let files = vec![
            mk("src/features/surveys/a.tsx"),
            mk("README.md"),
            mk("docs/api/spec.md"),
            mk("src/features/surveys/b.tsx"),
        ];
        let grouped = group_changed_files_by_dir(&files);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0], ("".to_string(), vec![1]));
        assert_eq!(grouped[1], ("docs/api".to_string(), vec![2]));
        assert_eq!(grouped[2], ("src/features/surveys".to_string(), vec![0, 3]));
    }
}
