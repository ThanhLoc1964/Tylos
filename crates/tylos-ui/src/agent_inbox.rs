//! Unified Agent Inbox / Activity Feed aggregating tasks across all `ProjectRegistry`
//! projects & `AgentTaskStore`s into `Needs Attention`, `Running`, `Ready for Review`
//! (`+N -M`), and `Failed/Exited`.

use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use std::path::PathBuf;
use std::rc::Rc;
use tylos_agent::AgentStatus;
use tylos_workspace::{
    AgentTaskRecord, PersistedTaskStatus, ProjectEntry, TaskCardStyle, TaskWorkspaceKind,
};

/// Activity bucket for the Unified Agent Inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboxBucket {
    NeedsAttention,
    Running,
    ReadyForReview,
    FailedOrExited,
}

impl InboxBucket {
    pub fn label(self) -> &'static str {
        match self {
            Self::NeedsAttention => "Needs Attention",
            Self::Running => "Running",
            Self::ReadyForReview => "Ready for Review",
            Self::FailedOrExited => "Failed / Exited",
        }
    }
}

/// Aggregated row representing a single agent task across any registered project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    pub task_id: String,
    pub project_id: String,
    pub project_name: String,
    pub repo_root: PathBuf,
    pub title: String,
    pub agent_profile_id: String,
    pub branch_label: String,
    pub is_worktree: bool,
    pub status: PersistedTaskStatus,
    pub live_status: Option<AgentStatus>,
    pub status_note: Option<String>,
    pub diff_additions: usize,
    pub diff_deletions: usize,
    pub unresolved_annotations: usize,
    pub active_ports: Vec<u16>,
    pub updated_at_unix: u64,
}

impl InboxItem {
    pub fn from_record(
        project: &ProjectEntry,
        record: &AgentTaskRecord,
        live_status: Option<AgentStatus>,
    ) -> Self {
        let (branch_label, is_worktree) = match &record.workspace_kind {
            TaskWorkspaceKind::Worktree { branch, .. } => (branch.clone(), true),
            TaskWorkspaceKind::CurrentTree => ("current tree".to_string(), false),
        };
        let unresolved_annotations = record
            .review_annotations
            .iter()
            .filter(|a| !a.resolved)
            .count();
        Self {
            task_id: record.id.clone(),
            project_id: project.id.clone(),
            project_name: project.name.clone(),
            repo_root: record.repo_root.clone(),
            title: record.title.clone(),
            agent_profile_id: record.agent_profile_id.clone(),
            branch_label,
            is_worktree,
            status: record.status,
            live_status,
            status_note: record.status_note.clone(),
            diff_additions: record.diff_additions,
            diff_deletions: record.diff_deletions,
            unresolved_annotations,
            active_ports: Vec::new(),
            updated_at_unix: record.updated_at_unix,
        }
    }

    pub fn bucket(&self) -> InboxBucket {
        classify_inbox_bucket(
            self.status,
            self.live_status,
            self.diff_additions,
            self.diff_deletions,
        )
    }

    pub fn has_diff_stats(&self) -> bool {
        self.diff_additions > 0 || self.diff_deletions > 0
    }
}

/// Classifies a task into one of the four Unified Inbox buckets.
/// When `live_status` is `Some(...)`, it takes precedence over stale persisted `status`.
pub fn classify_inbox_bucket(
    status: PersistedTaskStatus,
    live_status: Option<AgentStatus>,
    diff_additions: usize,
    diff_deletions: usize,
) -> InboxBucket {
    if let Some(live) = live_status {
        return match live {
            AgentStatus::WaitingForInput => InboxBucket::NeedsAttention,
            AgentStatus::Working => InboxBucket::Running,
            AgentStatus::Idle => {
                if matches!(
                    status,
                    PersistedTaskStatus::ReadyForReview | PersistedTaskStatus::Completed
                ) || (diff_additions + diff_deletions) > 0
                {
                    InboxBucket::ReadyForReview
                } else {
                    InboxBucket::FailedOrExited
                }
            }
            AgentStatus::Exited | AgentStatus::Failed => InboxBucket::FailedOrExited,
        };
    }

    match status {
        PersistedTaskStatus::WaitingForInput => InboxBucket::NeedsAttention,
        PersistedTaskStatus::Running => InboxBucket::Running,
        PersistedTaskStatus::ReadyForReview | PersistedTaskStatus::Completed => {
            InboxBucket::ReadyForReview
        }
        PersistedTaskStatus::Idle if (diff_additions + diff_deletions) > 0 => {
            InboxBucket::ReadyForReview
        }
        _ => InboxBucket::FailedOrExited,
    }
}

/// Grouped & filtered Inbox snapshot used by `AgentInboxView` and unit tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupedInbox {
    pub needs_attention: Vec<InboxItem>,
    pub running: Vec<InboxItem>,
    pub ready_for_review: Vec<InboxItem>,
    pub failed_or_exited: Vec<InboxItem>,
    pub total_needs_attention: usize,
    pub total_running: usize,
    pub total_ready_for_review: usize,
    pub total_failed_or_exited: usize,
}

impl GroupedInbox {
    pub fn total_filtered(&self) -> usize {
        self.needs_attention.len()
            + self.running.len()
            + self.ready_for_review.len()
            + self.failed_or_exited.len()
    }
}

/// Groups and filters `items` by `query` (case-insensitive substring match against
/// title, project name, branch, profile, or status note) and optional `bucket_filter`.
/// Items inside each bucket are sorted newest-first (`updated_at_unix` descending).
pub fn group_inbox_items(
    items: &[InboxItem],
    query: &str,
    bucket_filter: Option<InboxBucket>,
) -> GroupedInbox {
    let q = query.trim().to_ascii_lowercase();
    let mut sorted = items.to_vec();
    sorted.sort_by(|a, b| {
        b.updated_at_unix
            .cmp(&a.updated_at_unix)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });

    let mut out = GroupedInbox::default();

    for item in sorted {
        let bucket = item.bucket();
        let matches_query = q.is_empty()
            || item.title.to_ascii_lowercase().contains(&q)
            || item.project_name.to_ascii_lowercase().contains(&q)
            || item.branch_label.to_ascii_lowercase().contains(&q)
            || item.agent_profile_id.to_ascii_lowercase().contains(&q)
            || item
                .status_note
                .as_deref()
                .is_some_and(|n| n.to_ascii_lowercase().contains(&q));

        if !matches_query {
            continue;
        }

        match bucket {
            InboxBucket::NeedsAttention => out.total_needs_attention += 1,
            InboxBucket::Running => out.total_running += 1,
            InboxBucket::ReadyForReview => out.total_ready_for_review += 1,
            InboxBucket::FailedOrExited => out.total_failed_or_exited += 1,
        }

        if let Some(only) = bucket_filter
            && only != bucket
        {
            continue;
        }

        match bucket {
            InboxBucket::NeedsAttention => out.needs_attention.push(item),
            InboxBucket::Running => out.running.push(item),
            InboxBucket::ReadyForReview => out.ready_for_review.push(item),
            InboxBucket::FailedOrExited => out.failed_or_exited.push(item),
        }
    }

    out
}

fn format_relative_unix(ts: u64) -> String {
    if ts == 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(ts);
    let secs = now.saturating_sub(ts);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

pub type InboxSelectCallback =
    Rc<dyn Fn(String, String, InboxBucket, &mut Window, &mut App)>;

/// Isolated GPUI subview rendering the Unified Agent Inbox across all projects.
pub struct AgentInboxView {
    pub items: Vec<InboxItem>,
    pub selected_task_id: Option<String>,
    pub bucket_filter: Option<InboxBucket>,
    pub query: String,
    pub filter_input: Entity<InputState>,
    pub card_style: TaskCardStyle,
    pub show_branch: bool,
    pub show_ports: bool,
    on_select: Option<InboxSelectCallback>,
    on_refresh: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    _sub: Subscription,
}

impl AgentInboxView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter inbox by project, task, branch, agent...")
        });
        let sub = cx.subscribe_in(&filter_input, window, |this, entity, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                this.query = entity.read(cx).value().to_string();
                cx.notify();
            }
        });

        Self {
            items: Vec::new(),
            selected_task_id: None,
            bucket_filter: None,
            query: String::new(),
            filter_input,
            card_style: TaskCardStyle::Classic,
            show_branch: true,
            show_ports: true,
            on_select: None,
            on_refresh: None,
            _sub: sub,
        }
    }

    pub fn set_on_select(&mut self, cb: InboxSelectCallback) {
        self.on_select = Some(cb);
    }

    pub fn set_on_refresh(&mut self, cb: Rc<dyn Fn(&mut Window, &mut App)>) {
        self.on_refresh = Some(cb);
    }

    pub fn set_card_preferences(
        &mut self,
        style: TaskCardStyle,
        show_branch: bool,
        show_ports: bool,
    ) {
        self.card_style = style;
        self.show_branch = show_branch;
        self.show_ports = show_ports;
    }

    pub fn set_items(&mut self, items: Vec<InboxItem>, selected_task_id: Option<String>, cx: &mut Context<Self>) {
        self.items = items;
        self.selected_task_id = selected_task_id;
        cx.notify();
    }

    fn render_section(
        &self,
        bucket: InboxBucket,
        rows: &[InboxItem],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (badge_color, icon) = match bucket {
            InboxBucket::NeedsAttention => (warning(), LucideIcon::ShieldAlert),
            InboxBucket::Running => (info(), LucideIcon::Cpu),
            InboxBucket::ReadyForReview => (success(), LucideIcon::GitPullRequest),
            InboxBucket::FailedOrExited => (text_muted(), LucideIcon::CircleX),
        };

        v_flex()
            .w_full()
            .gap_1p5()
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Icon::new(icon).size(px(13.)).text_color(badge_color))
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_secondary())
                                    .child(bucket.label()),
                            ),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(99.))
                            .bg(bg_elevated())
                            .text_size(text_badge())
                            .text_color(badge_color)
                            .child(rows.len().to_string()),
                    ),
            )
            .children(rows.iter().enumerate().map(|(ix, item)| {
                let is_selected = self.selected_task_id.as_deref() == Some(item.task_id.as_str());
                let project_id = item.project_id.clone();
                let task_id = item.task_id.clone();
                let item_bucket = bucket;
                let cb = self.on_select.clone();
                let rel_time = format_relative_unix(item.updated_at_unix);

                v_flex()
                    .id((SharedString::from(format!("inbox-row-{bucket:?}")), ix))
                    .w_full()
                    .p_2p5()
                    .gap_1p5()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .bg(if is_selected { accent_bg() } else { bg_surface() })
                    .border_1()
                    .border_color(if is_selected { accent() } else { border_subtle() })
                    .hover(|s| s.bg(bg_elevated()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected_task_id = Some(task_id.clone());
                        if let Some(ref handler) = cb {
                            handler(project_id.clone(), task_id.clone(), item_bucket, window, cx);
                        }
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(bg_elevated())
                                            .text_size(text_badge())
                                            .text_color(accent())
                                            .flex_shrink_0()
                                            .child(SharedString::from(item.project_name.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(text_primary())
                                            .truncate()
                                            .child(SharedString::from(item.title.clone())),
                                    ),
                            )
                            .when(!rel_time.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(text_badge())
                                        .text_color(text_muted())
                                        .flex_shrink_0()
                                        .child(SharedString::from(rel_time)),
                                )
                            }),
                    )
                    .when(self.card_style != TaskCardStyle::Minimal, |card| {
                        card.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .min_w_0()
                                        .flex_1()
                                        .when(self.show_branch, |r| {
                                            r.child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(if item.is_worktree {
                                                            LucideIcon::GitBranch
                                                        } else {
                                                            LucideIcon::Folder
                                                        })
                                                        .size(px(11.))
                                                        .text_color(text_muted()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_meta())
                                                            .text_color(text_secondary())
                                                            .truncate()
                                                            .child(SharedString::from(
                                                                item.branch_label.clone(),
                                                            )),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .bg(bg_rail())
                                                .text_size(text_badge())
                                                .text_color(text_muted())
                                                .flex_shrink_0()
                                                .child(SharedString::from(
                                                    item.agent_profile_id.clone(),
                                                )),
                                        )
                                        .when(self.show_ports && !item.active_ports.is_empty(), |r| {
                                            r.children(item.active_ports.iter().take(2).map(|port| {
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .bg(accent_bg())
                                                    .text_size(text_badge())
                                                    .text_color(success())
                                                    .flex_shrink_0()
                                                    .child(format!(":{port}"))
                                            }))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .flex_shrink_0()
                                        .when(item.unresolved_annotations > 0, |el| {
                                            el.child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .bg(accent_bg())
                                                    .text_size(text_badge())
                                                    .text_color(warning())
                                                    .child(format!(
                                                        "{} note(s)",
                                                        item.unresolved_annotations
                                                    )),
                                            )
                                        })
                                        .when(item.has_diff_stats(), |el| {
                                            el.child(
                                                h_flex()
                                                    .gap_1()
                                                    .text_size(text_meta())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .child(
                                                        div()
                                                            .text_color(success())
                                                            .child(format!("+{}", item.diff_additions)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(danger())
                                                            .child(format!("-{}", item.diff_deletions)),
                                                    ),
                                            )
                                        }),
                                ),
                        )
                    })
                    .when(self.card_style == TaskCardStyle::Classic, |card| {
                        card.when_some(
                            item.status_note.as_ref().filter(|s| !s.trim().is_empty()),
                            |el, note| {
                                el.child(
                                    div()
                                        .text_size(text_meta())
                                        .text_color(
                                            if bucket == InboxBucket::FailedOrExited
                                                && item.status == PersistedTaskStatus::Failed
                                            {
                                                danger()
                                            } else {
                                                text_muted()
                                            },
                                        )
                                        .truncate()
                                        .child(SharedString::from(note.clone())),
                                )
                            },
                        )
                    })
            }))
    }
}

impl Render for AgentInboxView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let grouped = group_inbox_items(&self.items, &self.query, self.bucket_filter);
        let on_refresh = self.on_refresh.clone();

        v_flex()
            .size_full()
            .min_h_0()
            .bg(bg_canvas())
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border_subtle())
                    .bg(bg_surface())
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(Icon::new(LucideIcon::Inbox).size(px(15.)).text_color(accent()))
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child("UNIFIED AGENT INBOX"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("inbox-card-style")
                                            .ghost()
                                            .small()
                                            .label(self.card_style.label())
                                            .tooltip("Cycle task card style: Classic / Minimal / PR Focused")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.card_style = this.card_style.cycle();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("inbox-refresh")
                                            .ghost()
                                            .small()
                                            .icon(LucideIcon::RefreshCw)
                                            .tooltip("Refresh all project task stores")
                                            .on_click(move |_, window, cx| {
                                                if let Some(ref cb) = on_refresh {
                                                    cb(window, cx);
                                                }
                                            }),
                                    ),
                            ),
                    )
                    .child(Input::new(&self.filter_input).cleanable(true))
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .child(
                                Button::new("inbox-filter-all")
                                    .small()
                                    .with_variant(if self.bucket_filter.is_none() {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(SharedString::from(format!(
                                        "All ({})",
                                        grouped.total_needs_attention
                                            + grouped.total_running
                                            + grouped.total_ready_for_review
                                            + grouped.total_failed_or_exited
                                    )))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.bucket_filter = None;
                                        cx.notify();
                                    })),
                            )
                            .children(
                                [
                                    (InboxBucket::NeedsAttention, grouped.total_needs_attention, "Attention"),
                                    (InboxBucket::Running, grouped.total_running, "Running"),
                                    (InboxBucket::ReadyForReview, grouped.total_ready_for_review, "Review"),
                                    (InboxBucket::FailedOrExited, grouped.total_failed_or_exited, "Done/Failed"),
                                ]
                                .into_iter()
                                .enumerate()
                                .map(|(ix, (bucket, count, short_label))| {
                                    let active = self.bucket_filter == Some(bucket);
                                    Button::new(("inbox-filter-bucket", ix))
                                        .small()
                                        .with_variant(if active {
                                            gpui_kit::component::button::ButtonVariant::Primary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        })
                                        .label(SharedString::from(format!("{short_label} ({count})")))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.bucket_filter = if this.bucket_filter == Some(bucket) {
                                                None
                                            } else {
                                                Some(bucket)
                                            };
                                            cx.notify();
                                        }))
                                }),
                            ),
                    ),
            )
            .child(
                div()
                    .id("agent-inbox-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_3()
                    .child(if grouped.total_filtered() == 0 {
                        v_flex()
                            .p_6()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(LucideIcon::Inbox)
                                    .size(px(28.))
                                    .text_color(text_muted()),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_muted())
                                    .child("No agent tasks match the active filter. Launch a task to get started."),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .w_full()
                            .gap_4()
                            .when(!grouped.needs_attention.is_empty(), |el| {
                                el.child(self.render_section(
                                    InboxBucket::NeedsAttention,
                                    &grouped.needs_attention,
                                    cx,
                                ))
                            })
                            .when(!grouped.running.is_empty(), |el| {
                                el.child(self.render_section(
                                    InboxBucket::Running,
                                    &grouped.running,
                                    cx,
                                ))
                            })
                            .when(!grouped.ready_for_review.is_empty(), |el| {
                                el.child(self.render_section(
                                    InboxBucket::ReadyForReview,
                                    &grouped.ready_for_review,
                                    cx,
                                ))
                            })
                            .when(!grouped.failed_or_exited.is_empty(), |el| {
                                el.child(self.render_section(
                                    InboxBucket::FailedOrExited,
                                    &grouped.failed_or_exited,
                                    cx,
                                ))
                            })
                            .into_any_element()
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(
        id: &str,
        project: &str,
        title: &str,
        status: PersistedTaskStatus,
        live_status: Option<AgentStatus>,
        additions: usize,
        deletions: usize,
        updated_at: u64,
    ) -> InboxItem {
        InboxItem {
            task_id: id.to_string(),
            project_id: format!("p-{project}"),
            project_name: project.to_string(),
            repo_root: PathBuf::from(format!("d:/repos/{project}")),
            title: title.to_string(),
            agent_profile_id: "tylos-native".to_string(),
            branch_label: format!("agent/{id}"),
            is_worktree: true,
            status,
            live_status,
            status_note: None,
            diff_additions: additions,
            diff_deletions: deletions,
            unresolved_annotations: 0,
            active_ports: Vec::new(),
            updated_at_unix: updated_at,
        }
    }

    #[test]
    fn groups_and_sorts_inbox_items_into_four_buckets() {
        let items = vec![
            sample_item("t-attn", "api", "Approve rm command", PersistedTaskStatus::Running, Some(AgentStatus::WaitingForInput), 0, 0, 100),
            sample_item("t-run", "web", "Refactor router", PersistedTaskStatus::Running, Some(AgentStatus::Working), 0, 0, 200),
            sample_item("t-rev-1", "api", "Add OAuth", PersistedTaskStatus::ReadyForReview, None, 42, 7, 150),
            sample_item("t-rev-2", "core", "Idle with diff", PersistedTaskStatus::Idle, None, 3, 1, 300),
            sample_item("t-fail", "cli", "Broken build", PersistedTaskStatus::Failed, Some(AgentStatus::Failed), 0, 0, 50),
        ];

        let grouped = group_inbox_items(&items, "", None);
        assert_eq!(grouped.total_needs_attention, 1);
        assert_eq!(grouped.total_running, 1);
        assert_eq!(grouped.total_ready_for_review, 2);
        assert_eq!(grouped.total_failed_or_exited, 1);
        assert_eq!(grouped.needs_attention[0].task_id, "t-attn");
        assert_eq!(grouped.running[0].task_id, "t-run");
        // Sorted newest-first within ReadyForReview
        assert_eq!(grouped.ready_for_review[0].task_id, "t-rev-2");
        assert_eq!(grouped.ready_for_review[1].task_id, "t-rev-1");
        assert_eq!(grouped.ready_for_review[1].diff_additions, 42);
        assert_eq!(grouped.ready_for_review[1].diff_deletions, 7);
        assert_eq!(grouped.failed_or_exited[0].task_id, "t-fail");

        // Query & bucket filtering
        let filtered_api = group_inbox_items(&items, "api", Some(InboxBucket::ReadyForReview));
        assert_eq!(filtered_api.total_filtered(), 1);
        assert_eq!(filtered_api.ready_for_review[0].task_id, "t-rev-1");
    }
}
