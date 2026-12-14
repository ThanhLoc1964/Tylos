//! Multi-repository Source Control panel with dirty-first repo list, filename-first diffs,
//! flattened AI Commit Composer, 1-line branch/sync bar, and collapsible commit history.

use crate::state::{ContextMenuTarget, PendingConfirm, TylosAppView};
use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClipboardItem, Context, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tylos_git::{ChangedFile, FileStatus};

fn split_file_and_dir(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, file)) => (file, dir),
        None => (path, ""),
    }
}

fn format_tracking(ahead: usize, behind: usize) -> String {
    match (ahead, behind) {
        (0, 0) => String::new(),
        (a, 0) => format!(" ↑{a}"),
        (0, b) => format!(" ↓{b}"),
        (a, b) => format!(" ↑{a} ↓{b}"),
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
        let branches_expanded = self.git_branches_expanded;
        let commits_expanded = self.git_commits_expanded;
        let stashes_expanded = self.git_stashes_expanded;
        let git_amend = self.git_amend;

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
                    .px_3()
                    .py_1p5()
                    .cursor_pointer()
                    .bg(if is_selected {
                        bg_elevated()
                    } else {
                        bg_sidebar()
                    })
                    .hover(|s| s.bg(bg_elevated()))
                    .items_center()
                    .justify_between()
                    .gap_2()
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
                                .bg(accent()),
                        )
                    })
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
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
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .truncate()
                                    .child(SharedString::from(format!(
                                        "{}{}",
                                        repo.summary.branch, tracking
                                    ))),
                            ),
                    )
                    .when(total_changes > 0, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .rounded(px(99.))
                                .bg(bg_surface())
                                .text_size(text_badge())
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(warning())
                                .child(total_changes.to_string()),
                        )
                    })
            })
            .collect();

        let repo_list_section = if repo_rows.len() <= 5 {
            v_flex()
                .py_1()
                .border_b_1()
                .border_color(border_subtle())
                .children(repo_rows)
                .into_any_element()
        } else {
            div()
                .id("git-repo-list")
                .h(px(164.))
                .overflow_y_scrollbar()
                .py_1()
                .border_b_1()
                .border_color(border_subtle())
                .children(repo_rows)
                .into_any_element()
        };

        v_flex()
            .flex_1()
            .min_h_0()
            // Top filter & refresh bar
            .child(
                h_flex()
                    .px_2p5()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border_subtle())
                    .child(
                        h_flex()
                            .gap(px(2.))
                            .p(px(2.))
                            .rounded(px(6.))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_subtle())
                            .items_center()
                            .child(
                                div()
                                    .id("git-filter-dirty")
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .text_size(text_meta())
                                    .cursor_pointer()
                                    .when(show_dirty_only, |el| {
                                        el.bg(bg_elevated())
                                            .text_color(text_primary())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    })
                                    .when(!show_dirty_only, |el| {
                                        el.text_color(text_muted())
                                            .hover(|s| s.text_color(text_secondary()))
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.git_filter_dirty_only = true;
                                        cx.notify();
                                    }))
                                    .child(SharedString::from(format!(
                                        "Dirty ({dirty_repo_count})"
                                    ))),
                            )
                            .child(
                                div()
                                    .id("git-filter-all")
                                    .px_2p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .text_size(text_meta())
                                    .cursor_pointer()
                                    .when(!show_dirty_only, |el| {
                                        el.bg(bg_elevated())
                                            .text_color(text_primary())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    })
                                    .when(show_dirty_only, |el| {
                                        el.text_color(text_muted())
                                            .hover(|s| s.text_color(text_secondary()))
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.git_filter_dirty_only = false;
                                        cx.notify();
                                    }))
                                    .child(SharedString::from(format!("All ({total_repos})"))),
                            ),
                    )
                    .child(
                        Button::new("git-refresh-all")
                            .ghost()
                            .small()
                            .loading(git_busy)
                            .tooltip("Refresh All Repositories")
                            .icon(LucideIcon::RefreshCw)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_all_repos(window, cx);
                            })),
                    ),
            )
            // Compact dirty-first repository list
            .child(repo_list_section)
            // Active repository detail scroll area
            .child(
                div()
                    .id("git-active-repo-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            // Flattened Commit Composer (no box-in-box border clutter)
                            .child(
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .border_b_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .truncate()
                                                    .child(SharedString::from(
                                                        active_repo.summary.name.clone(),
                                                    )),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .flex_shrink_0()
                                                    .child(
                                                        Button::new("git-amend-toggle")
                                                            .small()
                                                            .with_variant(if git_amend {
                                                                gpui_kit::component::button::ButtonVariant::Primary
                                                            } else {
                                                                gpui_kit::component::button::ButtonVariant::Ghost
                                                            })
                                                            .label("Amend")
                                                            .tooltip("Amend previous commit")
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
                                                            .tooltip("Generate Commit Message (Ctrl+Alt+G)")
                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                this.generate_ai_commit_for_selected_repo(window, cx);
                                                            })),
                                                    ),
                                            ),
                                    )
                                    .child(Textarea::new(&self.commit_input))
                                    .when(ai_generating, |el| {
                                        el.child(
                                            div()
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .truncate()
                                                .child("Generating commit message..."),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .child(
                                                Button::new("git-commit-btn")
                                                    .primary()
                                                    .small()
                                                    .disabled(git_busy)
                                                    .icon(LucideIcon::Check)
                                                    .label(if git_amend { "Amend" } else { "Commit" })
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.commit_selected_repo(false, window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("git-commit-push-btn")
                                                    .secondary()
                                                    .small()
                                                    .disabled(git_busy)
                                                    .tooltip("Commit & Push")
                                                    .icon(LucideIcon::Upload)
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.commit_selected_repo(true, window, cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Staged & Unstaged Changes (primary vertical real estate)
                            .child(
                                v_flex()
                                    .p_2p5()
                                    .gap_3()
                                    .when(!active_repo.staged.is_empty(), |el| {
                                        el.child(self.render_change_group(
                                            "STAGED CHANGES",
                                            true,
                                            &repo_root,
                                            &active_repo.staged,
                                            cx,
                                        ))
                                    })
                                    .child(self.render_change_group(
                                        "CHANGES",
                                        false,
                                        &repo_root,
                                        &active_repo.unstaged,
                                        cx,
                                    )),
                            )
                            // Compact 1-Line Branch & Sync Bar (expands on click)
                            .child(
                                v_flex()
                                    .px_2p5()
                                    .py_2()
                                    .gap_2()
                                    .border_t_1()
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
                                                    .py_1()
                                                    .rounded(px(5.))
                                                    .gap_1p5()
                                                    .items_center()
                                                    .min_w_0()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(bg_elevated()))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.git_branches_expanded =
                                                            !this.git_branches_expanded;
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
                                                        .size(icon_sm())
                                                        .text_color(text_muted()),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .flex_shrink_0()
                                                    .child(if active_repo.summary.behind > 0 {
                                                        Button::new("git-pull")
                                                            .secondary()
                                                            .small()
                                                            .disabled(git_busy)
                                                            .icon(LucideIcon::ArrowDown)
                                                            .label(SharedString::from(
                                                                if active_repo.summary.ahead == 0 {
                                                                    format!(
                                                                        "Pull {}",
                                                                        active_repo.summary.behind
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "{}",
                                                                        active_repo.summary.behind
                                                                    )
                                                                },
                                                            ))
                                                            .tooltip("Pull incoming commits")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.sync_selected_repo(
                                                                        "pull", window, cx,
                                                                    );
                                                                },
                                                            ))
                                                    } else {
                                                        Button::new("git-pull")
                                                            .ghost()
                                                            .small()
                                                            .disabled(git_busy)
                                                            .icon(LucideIcon::ArrowDown)
                                                            .tooltip("Pull")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.sync_selected_repo(
                                                                        "pull", window, cx,
                                                                    );
                                                                },
                                                            ))
                                                    })
                                                    .child(if active_repo.summary.ahead > 0 {
                                                        Button::new("git-push")
                                                            .secondary()
                                                            .small()
                                                            .disabled(git_busy)
                                                            .icon(LucideIcon::ArrowUp)
                                                            .label(SharedString::from(
                                                                if active_repo.summary.behind == 0 {
                                                                    format!(
                                                                        "Push {}",
                                                                        active_repo.summary.ahead
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "{}",
                                                                        active_repo.summary.ahead
                                                                    )
                                                                },
                                                            ))
                                                            .tooltip("Push outgoing commits")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.sync_selected_repo(
                                                                        "push", window, cx,
                                                                    );
                                                                },
                                                            ))
                                                    } else {
                                                        Button::new("git-push")
                                                            .ghost()
                                                            .small()
                                                            .disabled(git_busy)
                                                            .icon(LucideIcon::ArrowUp)
                                                            .tooltip("Push")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.sync_selected_repo(
                                                                        "push", window, cx,
                                                                    );
                                                                },
                                                            ))
                                                    })
                                                    .child(
                                                        Button::new("git-fetch")
                                                            .ghost()
                                                            .small()
                                                            .disabled(git_busy)
                                                            .icon(LucideIcon::CloudDownload)
                                                            .tooltip("Fetch --all")
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.sync_selected_repo(
                                                                        "fetch", window, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .when(branches_expanded, |el| {
                                        el.child(
                                            v_flex()
                                                .gap_1p5()
                                                .pt_1()
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .flex_wrap()
                                                        .children(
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
                                                                        .label(SharedString::from(
                                                                            br.name.clone(),
                                                                        ))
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
                                                                .child(
                                                                    Input::new(&self.branch_input)
                                                                        .small(),
                                                                ),
                                                        )
                                                        .child(
                                                            Button::new("git-new-branch")
                                                                .secondary()
                                                                .small()
                                                                .icon(LucideIcon::GitBranchPlus)
                                                                .label("Create")
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.create_new_branch_from_input(window, cx);
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                    }),
                            )
                            // Collapsible Recent Commits
                            .child(
                                v_flex()
                                    .px_2p5()
                                    .py_2()
                                    .gap_1()
                                    .border_t_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .id("git-toggle-commits")
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.git_commits_expanded =
                                                    !this.git_commits_expanded;
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_muted())
                                                    .child(format!(
                                                        "RECENT COMMITS ({})",
                                                        active_repo.recent_commits.len()
                                                    )),
                                            )
                                            .child(
                                                Icon::new(if commits_expanded {
                                                    LucideIcon::ChevronDown
                                                } else {
                                                    LucideIcon::ChevronRight
                                                })
                                                .size(icon_sm())
                                                .text_color(text_muted()),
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
                                                    .py_1p5()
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
                                                            .gap(px(2.))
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
                                                                            .text_size(text_meta())
                                                                            .text_color(text_muted())
                                                                            .truncate()
                                                                            .child(SharedString::from(
                                                                                c.author.clone(),
                                                                            )),
                                                                    )
                                                                    .when(!rel_time.is_empty(), |el| {
                                                                        el.child(
                                                                            div()
                                                                                .text_size(text_meta())
                                                                                .text_color(text_muted())
                                                                                .flex_shrink_0()
                                                                                .child(SharedString::from(
                                                                                    format!("· {rel_time}"),
                                                                                )),
                                                                        )
                                                                    })
                                                                    .child(
                                                                        div()
                                                                            .text_size(text_meta())
                                                                            .text_color(text_muted())
                                                                            .flex_shrink_0()
                                                                            .child("·"),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .font_family(mono_font_family())
                                                                            .text_size(text_meta())
                                                                            .text_color(text_muted())
                                                                            .flex_shrink_0()
                                                                            .child(SharedString::from(
                                                                                c.short_id.clone(),
                                                                            )),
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
                                    .px_2p5()
                                    .py_2()
                                    .gap_1p5()
                                    .border_t_1()
                                    .border_color(border_subtle())
                                    .child(
                                        h_flex()
                                            .id("git-toggle-stashes")
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.git_stashes_expanded =
                                                    !this.git_stashes_expanded;
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_muted())
                                                    .child(format!(
                                                        "STASHES ({})",
                                                        active_repo.stashes.len()
                                                    )),
                                            )
                                            .child(
                                                Icon::new(if stashes_expanded {
                                                    LucideIcon::ChevronDown
                                                } else {
                                                    LucideIcon::ChevronRight
                                                })
                                                .size(icon_sm())
                                                .text_color(text_muted()),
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
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .child(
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
                                                                            .size(px(11.)),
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
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_change_group(
        &self,
        title: &'static str,
        staged: bool,
        repo_root: &PathBuf,
        files: &[ChangedFile],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = files.len();
        let root_for_all = repo_root.clone();

        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(text_meta())
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(text_muted())
                            .child(format!("{title} ({count})")),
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
                                .label(if staged { "Unstage All" } else { "Stage All" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.stage_or_unstage_all(root_for_all.clone(), !staged, window, cx);
                                })),
                        )
                    }),
            )
            .children(if files.is_empty() {
                vec![div()
                    .text_size(text_body())
                    .text_color(text_muted())
                    .px_1()
                    .child("Clean")
                    .into_any_element()]
            } else {
                files
                    .iter()
                    .enumerate()
                    .map(|(ix, file)| {
                        let root_click = repo_root.clone();
                        let root_open = repo_root.clone();
                        let root_act = repo_root.clone();
                        let root_discard = repo_root.clone();
                        let rel = file.path.clone();
                        let rel_open = file.path.clone();
                        let rel_act = file.path.clone();
                        let rel_discard = file.path.clone();
                        let rel_ours = file.path.clone();
                        let rel_theirs = file.path.clone();
                        let root_ours = repo_root.clone();
                        let root_theirs = repo_root.clone();
                        let untracked = file.status == FileStatus::Untracked;
                        let is_conflicted = file.status == FileStatus::Conflicted;
                        let badge = file.status.badge();
                        let badge_color = git_status_color(file.status);
                        let (file_name, dir_part) = split_file_and_dir(&file.path);
                        let file_name_owned = file_name.to_string();
                        let dir_owned = dir_part.to_string();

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

                        h_flex()
                            .id(row_id)
                            .px_2()
                            .py_1p5()
                            .rounded(px(5.))
                            .gap_2()
                            .items_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(bg_elevated()))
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
                            .child(
                                div()
                                    .w(px(16.))
                                    .flex_shrink_0()
                                    .text_size(text_badge())
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(badge_color)
                                    .child(badge),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_baseline()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(text_body())
                                            .text_color(text_primary())
                                            .child(SharedString::from(file_name_owned)),
                                    )
                                    .when(!dir_owned.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(text_meta())
                                                .text_color(text_muted())
                                                .truncate()
                                                .child(SharedString::from(dir_owned)),
                                        )
                                    }),
                            )
                            .child(
                                Button::new(open_id)
                                    .ghost()
                                    .small()
                                    .tooltip("Open File")
                                    .icon(LucideIcon::FileCode)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_file_in_tab(
                                            root_open.join(&rel_open),
                                            None,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .when(is_conflicted, |el| {
                                el.child(
                                    Button::new(("ours-btn", ix))
                                        .secondary()
                                        .small()
                                        .label("Ours")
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
                                        .label("Theirs")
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
                                )
                            })
                            .when(!staged, |el| {
                                el.child(
                                    Button::new(("discard-btn", ix))
                                        .ghost()
                                        .small()
                                        .tooltip("Discard Changes")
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
                                    .tooltip(if staged { "Unstage File" } else { "Stage File" })
                                    .icon(if staged {
                                        LucideIcon::Minus
                                    } else {
                                        LucideIcon::Plus
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.stage_or_unstage_file(
                                            root_act.clone(),
                                            rel_act.clone(),
                                            !staged,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .into_any_element()
                    })
                    .collect()
            })
    }
}
