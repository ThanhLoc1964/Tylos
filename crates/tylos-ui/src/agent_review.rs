//! Isolated GPUI `AgentReviewView` entity for Worktree Diff Review, inline
//! `file:line + note` annotations (`DiffAnnotation`), AI Commit -> Merge/Squash/Rebase ->
//! Archive Worktree pipeline, `"Open in Editor"`, and Fan-out / Compare Agents panel.

use crate::theme::*;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffFile, DiffLinePosition, DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use tylos_agent::{
    AgentProfile, FanOutBranchInfo, FanOutDiffEntry, format_review_comments_prompt,
};
use tylos_git::{MergeStrategy, WorktreeDiffSummary};
use tylos_workspace::agent_store::unix_timestamp_secs;
use tylos_workspace::{AnnotationSide, ReviewAnnotation};

/// Sub-tab inside the Review / Compare workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSubTab {
    DiffReview,
    CompareFanOut,
}

/// Pure review annotation state container (unit-tested independently of GPUI windowing).
#[derive(Debug, Clone, Default)]
pub struct ReviewAnnotationModel {
    pub annotations: Vec<ReviewAnnotation>,
    pub next_seq: u64,
}

impl ReviewAnnotationModel {
    pub fn from_vec(annotations: Vec<ReviewAnnotation>) -> Self {
        let next_seq = annotations.len() as u64 + 1;
        Self {
            annotations,
            next_seq,
        }
    }

    pub fn add_annotation(
        &mut self,
        file_path: String,
        line: u32,
        side: AnnotationSide,
        note: String,
    ) -> Option<ReviewAnnotation> {
        let trimmed = note.trim();
        if trimmed.is_empty() || file_path.trim().is_empty() {
            return None;
        }
        self.next_seq += 1;
        let ann = ReviewAnnotation {
            id: format!("ann-{}-{}", unix_timestamp_secs(), self.next_seq),
            file_path,
            line: line.max(1),
            side,
            note: trimmed.to_string(),
            resolved: false,
            created_at_unix: unix_timestamp_secs(),
            ..Default::default()
        };
        self.annotations.push(ann.clone());
        Some(ann)
    }

    pub fn toggle_resolved(&mut self, annotation_id: &str) -> bool {
        if let Some(a) = self.annotations.iter_mut().find(|a| a.id == annotation_id) {
            a.resolved = !a.resolved;
            return true;
        }
        false
    }

    pub fn remove_annotation(&mut self, annotation_id: &str) -> bool {
        let before = self.annotations.len();
        self.annotations.retain(|a| a.id != annotation_id);
        self.annotations.len() != before
    }

    pub fn unresolved_count(&self) -> usize {
        self.annotations.iter().filter(|a| !a.resolved).count()
    }

    pub fn build_agent_prompt(&self) -> String {
        format_review_comments_prompt(&self.annotations)
    }
}

/// Pure fan-out comparison selection model (unit-tested independently of GPUI windowing).
#[derive(Debug, Clone, Default)]
pub struct FanOutComparisonState {
    pub group_id: Option<String>,
    pub branches: Vec<FanOutBranchInfo>,
    pub diffs: Vec<FanOutDiffEntry>,
    pub selected_branch: Option<String>,
    pub running: bool,
}

impl FanOutComparisonState {
    pub fn set_branches(&mut self, group_id: String, branches: Vec<FanOutBranchInfo>) {
        self.group_id = Some(group_id);
        self.selected_branch = branches.first().map(|b| b.branch.clone());
        self.branches = branches;
        self.diffs.clear();
    }

    pub fn set_diffs(&mut self, diffs: Vec<FanOutDiffEntry>) {
        if self.selected_branch.is_none()
            || !diffs
                .iter()
                .any(|d| Some(&d.branch) == self.selected_branch.as_ref())
        {
            self.selected_branch = diffs.first().map(|d| d.branch.clone());
        }
        self.diffs = diffs;
    }

    pub fn select_branch(&mut self, branch: &str) -> bool {
        if self.branches.iter().any(|b| b.branch == branch)
            || self.diffs.iter().any(|d| d.branch == branch)
        {
            self.selected_branch = Some(branch.to_string());
            true
        } else {
            false
        }
    }

    pub fn selected_diff(&self) -> Option<&FanOutDiffEntry> {
        let target = self.selected_branch.as_deref()?;
        self.diffs.iter().find(|d| d.branch == target)
    }
}

pub type SendReviewPromptCallback = Rc<dyn Fn(String, String, &mut Window, &mut App)>;
pub type AnnotationsChangedCallback =
    Rc<dyn Fn(String, Vec<ReviewAnnotation>, &mut Window, &mut App)>;
pub type OpenInEditorCallback = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub type GenerateAiCommitCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type MergeWorktreeCallback =
    Rc<dyn Fn(String, String, MergeStrategy, String, bool, &mut Window, &mut App)>;
pub type ArchiveWorktreeCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type RefreshDiffCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type LaunchFanOutCallback =
    Rc<dyn Fn(String, String, Vec<String>, &mut Window, &mut App)>;
pub type CompareFanOutCallback = Rc<dyn Fn(Vec<FanOutBranchInfo>, &mut Window, &mut App)>;
pub type PickFanOutWinnerCallback =
    Rc<dyn Fn(String, MergeStrategy, String, &mut Window, &mut App)>;
pub type CreatePrCallback = Rc<dyn Fn(String, String, &mut Window, &mut App)>;
pub type RunReviewVerifyCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Isolated GPUI subview for reviewing agent worktree diffs, adding inline annotations,
/// running 1-click AI Commit + Merge/Squash/Rebase + Archive, and comparing Fan-out branches.
pub struct AgentReviewView {
    pub active_subtab: ReviewSubTab,
    pub task_id: Option<String>,
    pub task_title: String,
    pub worktree_path: Option<PathBuf>,
    pub branch_name: Option<String>,
    pub base_branch: String,

    pub diff_state: Entity<DiffState>,
    pub diff_mode: DiffMode,
    pub diff_summary: Option<WorktreeDiffSummary>,
    pub annotations: ReviewAnnotationModel,

    // Draft inline annotation composer
    pub draft_target: Option<(String, u32, AnnotationSide)>,
    pub draft_note_input: Entity<InputState>,

    // Commit & Merge pipeline controls
    pub commit_msg_input: Entity<InputState>,
    pub target_branch_input: Entity<InputState>,
    pub merge_strategy: MergeStrategy,
    pub archive_after_merge: bool,
    pub viewed_files: HashSet<String>,
    pub verification_passed: Option<bool>,
    pub pr_url: Option<String>,
    pub pr_checks_output: Option<String>,
    pub busy_label: Option<String>,

    // Fan-out / Compare Agents
    pub available_profiles: Vec<AgentProfile>,
    pub selected_fan_out_profiles: HashSet<String>,
    pub fan_out_prompt_input: Entity<TextareaState>,
    pub fan_out_base_input: Entity<InputState>,
    pub fan_out_state: FanOutComparisonState,
    pub fan_out_diff_states: HashMap<String, Entity<DiffState>>,
    pub fan_out_side_by_side: bool,

    // Callbacks
    on_send_review_prompt: Option<SendReviewPromptCallback>,
    on_annotations_changed: Option<AnnotationsChangedCallback>,
    on_open_in_editor: Option<OpenInEditorCallback>,
    on_generate_ai_commit: Option<GenerateAiCommitCallback>,
    on_merge_worktree: Option<MergeWorktreeCallback>,
    on_archive_worktree: Option<ArchiveWorktreeCallback>,
    on_refresh_diff: Option<RefreshDiffCallback>,
    on_launch_fan_out: Option<LaunchFanOutCallback>,
    on_compare_fan_out: Option<CompareFanOutCallback>,
    on_pick_winner: Option<PickFanOutWinnerCallback>,
    on_create_pr: Option<CreatePrCallback>,
    on_run_verification: Option<RunReviewVerifyCallback>,
    on_check_pr_ci: Option<RunReviewVerifyCallback>,
}

impl AgentReviewView {
    pub fn new(profiles: Vec<AgentProfile>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let diff_state = cx.new(|cx| DiffState::new(Vec::new(), cx));
        let draft_note_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Review note for this line...")
        });
        let commit_msg_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Commit message...")
        });
        let target_branch_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("Target branch (e.g. main)");
            st.set_value("main", window, cx);
            st
        });
        let fan_out_prompt_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .placeholder("Enter 1 prompt to compare 2-3 agents in parallel worktrees...")
        });
        let fan_out_base_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("Base branch (e.g. main)");
            st.set_value("main", window, cx);
            st
        });

        let mut selected_fan_out_profiles = HashSet::new();
        for p in profiles.iter().take(2) {
            selected_fan_out_profiles.insert(p.id.clone());
        }

        Self {
            active_subtab: ReviewSubTab::DiffReview,
            task_id: None,
            task_title: "No task selected".to_string(),
            worktree_path: None,
            branch_name: None,
            base_branch: "main".to_string(),
            diff_state,
            diff_mode: DiffMode::Unified,
            diff_summary: None,
            annotations: ReviewAnnotationModel::default(),
            draft_target: None,
            draft_note_input,
            commit_msg_input,
            target_branch_input,
            merge_strategy: MergeStrategy::Merge,
            archive_after_merge: true,
            viewed_files: HashSet::new(),
            verification_passed: None,
            pr_url: None,
            pr_checks_output: None,
            busy_label: None,
            available_profiles: profiles,
            selected_fan_out_profiles,
            fan_out_prompt_input,
            fan_out_base_input,
            fan_out_state: FanOutComparisonState::default(),
            fan_out_diff_states: HashMap::new(),
            fan_out_side_by_side: false,
            on_send_review_prompt: None,
            on_annotations_changed: None,
            on_open_in_editor: None,
            on_generate_ai_commit: None,
            on_merge_worktree: None,
            on_archive_worktree: None,
            on_refresh_diff: None,
            on_launch_fan_out: None,
            on_compare_fan_out: None,
            on_pick_winner: None,
            on_create_pr: None,
            on_run_verification: None,
            on_check_pr_ci: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_callbacks(
        &mut self,
        on_send_review_prompt: SendReviewPromptCallback,
        on_annotations_changed: AnnotationsChangedCallback,
        on_open_in_editor: OpenInEditorCallback,
        on_generate_ai_commit: GenerateAiCommitCallback,
        on_merge_worktree: MergeWorktreeCallback,
        on_archive_worktree: ArchiveWorktreeCallback,
        on_refresh_diff: RefreshDiffCallback,
        on_launch_fan_out: LaunchFanOutCallback,
        on_compare_fan_out: CompareFanOutCallback,
        on_pick_winner: PickFanOutWinnerCallback,
    ) {
        self.on_send_review_prompt = Some(on_send_review_prompt);
        self.on_annotations_changed = Some(on_annotations_changed);
        self.on_open_in_editor = Some(on_open_in_editor);
        self.on_generate_ai_commit = Some(on_generate_ai_commit);
        self.on_merge_worktree = Some(on_merge_worktree);
        self.on_archive_worktree = Some(on_archive_worktree);
        self.on_refresh_diff = Some(on_refresh_diff);
        self.on_launch_fan_out = Some(on_launch_fan_out);
        self.on_compare_fan_out = Some(on_compare_fan_out);
        self.on_pick_winner = Some(on_pick_winner);
    }

    pub fn set_extra_callbacks(
        &mut self,
        on_create_pr: CreatePrCallback,
        on_run_verification: RunReviewVerifyCallback,
    ) {
        self.on_create_pr = Some(on_create_pr);
        self.on_run_verification = Some(on_run_verification);
    }

    pub fn set_on_check_pr_ci(&mut self, on_check_pr_ci: RunReviewVerifyCallback) {
        self.on_check_pr_ci = Some(on_check_pr_ci);
    }

    pub fn set_pr_checks_output(&mut self, output: Option<String>, cx: &mut Context<Self>) {
        self.pr_checks_output = output;
        cx.notify();
    }

    pub fn set_task_metadata(
        &mut self,
        verification_passed: Option<bool>,
        pr_url: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.verification_passed = verification_passed;
        self.pr_url = pr_url;
        cx.notify();
    }

    /// Focuses the Diff Review view on a specific changed file path clicked from Right Inspector.
    pub fn focus_file_in_diff(&mut self, rel_path: &str, cx: &mut Context<Self>) {
        if let Some(ref summary) = self.diff_summary {
            let target_marker = format!("diff --git a/{rel_path} ");
            let alt_marker = format!("+++ b/{rel_path}");
            let mut extracted = String::new();
            let mut capturing = false;
            for line in summary.raw_patch.lines() {
                if line.starts_with("diff --git ") {
                    capturing = line.starts_with(&target_marker) || line.ends_with(&format!(" b/{rel_path}"));
                }
                if capturing {
                    extracted.push_str(line);
                    extracted.push('\n');
                }
            }
            if !extracted.is_empty() || summary.raw_patch.contains(&alt_marker) {
                let patch = if extracted.is_empty() {
                    summary.raw_patch.clone()
                } else {
                    extracted
                };
                let files = DiffFile::parse(&patch).unwrap_or_default();
                let mode = self.diff_mode;
                self.diff_state.update(cx, |ds, cx| {
                    ds.set_files(files, cx);
                    ds.set_mode(mode, cx);
                });
            }
        }
        cx.notify();
    }

    pub fn set_profiles(&mut self, profiles: Vec<AgentProfile>, cx: &mut Context<Self>) {
        self.available_profiles = profiles;
        cx.notify();
    }

    pub fn load_task_review(
        &mut self,
        task_id: Option<String>,
        task_title: String,
        worktree_path: Option<PathBuf>,
        branch_name: Option<String>,
        base_branch: String,
        annotations: Vec<ReviewAnnotation>,
        diff_summary: Option<WorktreeDiffSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.task_id = task_id;
        self.task_title = task_title;
        self.worktree_path = worktree_path;
        self.branch_name = branch_name;
        self.base_branch = base_branch.clone();
        self.annotations = ReviewAnnotationModel::from_vec(annotations);
        self.draft_target = None;
        self.pr_checks_output = None;
        self.target_branch_input
            .update(cx, |inp, cx| inp.set_value(base_branch, window, cx));
        self.apply_diff_summary(diff_summary, cx);
    }

    pub fn apply_diff_summary(
        &mut self,
        summary: Option<WorktreeDiffSummary>,
        cx: &mut Context<Self>,
    ) {
        let files = summary
            .as_ref()
            .filter(|s| !s.raw_patch.trim().is_empty())
            .and_then(|s| DiffFile::parse(&s.raw_patch).ok())
            .unwrap_or_default();
        let mode = self.diff_mode;
        self.diff_summary = summary;
        self.diff_state.update(cx, |ds, cx| {
            ds.set_files(files, cx);
            ds.set_mode(mode, cx);
        });
        cx.notify();
    }

    pub fn set_commit_message(&mut self, msg: String, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_msg_input
            .update(cx, |inp, cx| inp.set_value(msg, window, cx));
        cx.notify();
    }

    pub fn set_busy(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        self.busy_label = label;
        cx.notify();
    }

    pub fn set_fan_out_branches(
        &mut self,
        group_id: String,
        branches: Vec<FanOutBranchInfo>,
        cx: &mut Context<Self>,
    ) {
        self.fan_out_state.running = false;
        self.fan_out_state.set_branches(group_id, branches);
        self.active_subtab = ReviewSubTab::CompareFanOut;
        cx.notify();
    }

    pub fn set_fan_out_diffs(&mut self, diffs: Vec<FanOutDiffEntry>, cx: &mut Context<Self>) {
        self.fan_out_diff_states.clear();
        for entry in &diffs {
            let files = if entry.diff.raw_patch.trim().is_empty() {
                Vec::new()
            } else {
                DiffFile::parse(&entry.diff.raw_patch).unwrap_or_default()
            };
            let st = cx.new(|cx| {
                let mut ds = DiffState::new(files, cx);
                ds.set_mode(DiffMode::Unified, cx);
                ds
            });
            self.fan_out_diff_states.insert(entry.branch.clone(), st);
        }
        self.fan_out_state.set_diffs(diffs);
        cx.notify();
    }

    pub fn clear_fan_out(&mut self, cx: &mut Context<Self>) {
        self.fan_out_state = FanOutComparisonState::default();
        self.fan_out_diff_states.clear();
        cx.notify();
    }

    pub fn set_fan_out_running(&mut self, running: bool, cx: &mut Context<Self>) {
        self.fan_out_state.running = running;
        cx.notify();
    }

    fn persist_annotations(&self, window: &mut Window, cx: &mut App) {
        if let Some(ref tid) = self.task_id
            && let Some(ref cb) = self.on_annotations_changed
        {
            cb(tid.clone(), self.annotations.annotations.clone(), window, cx);
        }
    }

    fn commit_draft_annotation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((file_path, line, side)) = self.draft_target.take() else {
            return;
        };
        let note = self.draft_note_input.read(cx).value().to_string();
        if self
            .annotations
            .add_annotation(file_path, line, side, note)
            .is_some()
        {
            self.draft_note_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
            self.persist_annotations(window, cx);
        }
        cx.notify();
    }

    fn render_diff_review_body(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let unresolved = self.annotations.unresolved_count();
        let (add_count, del_count, file_count) = self
            .diff_summary
            .as_ref()
            .map(|s| (s.additions, s.deletions, s.files_changed))
            .unwrap_or((0, 0, 0));

        let diff_annotations: Vec<DiffAnnotation> = self
            .annotations
            .annotations
            .iter()
            .map(|ann| {
                let side = match ann.side {
                    AnnotationSide::Old => DiffSide::Original,
                    AnnotationSide::New => DiffSide::Modified,
                };
                DiffAnnotation::line(
                    SharedString::from(ann.id.clone()),
                    DiffLinePosition::new(SharedString::from(ann.file_path.clone()), side, ann.line as usize),
                )
            })
            .collect();

        let ann_map: HashMap<String, ReviewAnnotation> = self
            .annotations
            .annotations
            .iter()
            .map(|a| (a.id.clone(), a.clone()))
            .collect();
        let weak_self = cx.entity().downgrade();
        let weak_line_click = cx.entity().downgrade();

        let mode_label = match self.diff_mode {
            DiffMode::Split => "Split",
            _ => "Unified",
        };
        let can_open_editor = self.worktree_path.is_some();
        let has_worktree = self.worktree_path.is_some() && self.branch_name.is_some();

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            // Review Toolbar: Diff Stats + Open in Editor + Send Comments + Mode + Refresh
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .bg(bg_surface())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(text_primary())
                                    .child(SharedString::from(format!("{file_count} file(s)"))),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(success())
                                    .child(format!("+{add_count}")),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(danger())
                                    .child(format!("-{del_count}")),
                            )
                            .when_some(self.branch_name.as_ref(), |el, branch| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(accent_bg())
                                        .text_size(text_meta())
                                        .text_color(accent())
                                        .child(SharedString::from(branch.clone())),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .flex_wrap()
                            .when(unresolved > 0, |el| {
                                el.child(
                                    Button::new("review-send-comments")
                                        .primary()
                                        .small()
                                        .icon(LucideIcon::Send)
                                        .label(SharedString::from(format!(
                                            "Send Review Comments ({unresolved})"
                                        )))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let prompt = this.annotations.build_agent_prompt();
                                            if !prompt.is_empty()
                                                && let Some(ref tid) = this.task_id
                                                && let Some(ref cb) = this.on_send_review_prompt
                                            {
                                                cb(tid.clone(), prompt, window, cx);
                                            }
                                        })),
                                )
                            })
                            .when(can_open_editor, |el| {
                                el.child(
                                    Button::new("review-open-editor")
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::ExternalLink)
                                        .label("Open in Editor")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if let Some(ref wt) = this.worktree_path
                                                && let Some(ref cb) = this.on_open_in_editor
                                            {
                                                cb(wt.clone(), window, cx);
                                            }
                                        })),
                                )
                            })
                                .child(
                                    Button::new("review-run-verify")
                                        .secondary()
                                        .small()
                                        .icon(LucideIcon::Check)
                                        .label(match self.verification_passed {
                                            Some(true) => "Verified ✓",
                                            Some(false) => "Verify Failed ✗",
                                            None => "Run Verify",
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if let Some(ref tid) = this.task_id
                                                && let Some(ref cb) = this.on_run_verification
                                            {
                                                cb(tid.clone(), window, cx);
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("review-diff-mode")
                                    .secondary()
                                    .small()
                                    .label(SharedString::from(format!("View: {mode_label}")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.diff_mode = match this.diff_mode {
                                            DiffMode::Split => DiffMode::Unified,
                                            _ => DiffMode::Split,
                                        };
                                        let m = this.diff_mode;
                                        this.diff_state.update(cx, |ds, cx| ds.set_mode(m, cx));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("review-refresh-diff")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::RefreshCw)
                                    .tooltip("Refresh Worktree Diff")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(ref tid) = this.task_id
                                            && let Some(ref cb) = this.on_refresh_diff
                                        {
                                            cb(tid.clone(), window, cx);
                                        }
                                    })),
                            ),
                    ),
            )
            // Inline draft note composer (when user clicks a line or + Add Annotation)
            .when_some(self.draft_target.as_ref(), |el, (file, line, side)| {
                let side_lbl = match side {
                    AnnotationSide::Old => "old",
                    AnnotationSide::New => "new",
                };
                el.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .bg(bg_elevated())
                        .border_b_1()
                        .border_color(accent())
                        .items_center()
                        .child(
                            div()
                                .text_size(text_body())
                                .font_family(mono_font_family())
                                .text_color(accent())
                                .flex_shrink_0()
                                .child(SharedString::from(format!("{file}:{line} ({side_lbl})"))),
                        )
                        .child(div().flex_1().child(Input::new(&self.draft_note_input).cleanable(true)))
                        .child(
                            Button::new("draft-ann-save")
                                .primary()
                                .small()
                                .label("Add Note")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.commit_draft_annotation(window, cx);
                                })),
                        )
                        .child(
                            Button::new("draft-ann-cancel")
                                .ghost()
                                .small()
                                .icon(LucideIcon::X)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.draft_target = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // Virtualized GPUI Diff surface with inline review annotations
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(bg_canvas())
                    .child(if file_count == 0 {
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                Icon::new(LucideIcon::FileDiff)
                                    .size(px(26.))
                                    .text_color(text_muted()),
                            )
                            .child(
                                div()
                                    .text_size(text_body())
                                    .text_color(text_muted())
                                    .child("No uncommitted or branch changes relative to base ref yet."),
                            )
                            .into_any_element()
                    } else {
                        Diff::new(&self.diff_state)
                            .h_full()
                            .w_full()
                            .annotations(diff_annotations)
                            .annotation_content(move |diff_ann, _, _| {
                                let id_str = diff_ann.id().to_string();
                                let ann_opt = ann_map.get(&id_str).cloned();
                                let resolved = ann_opt.as_ref().is_some_and(|a| a.resolved);
                                let note_text = ann_opt
                                    .as_ref()
                                    .map(|a| a.note.clone())
                                    .unwrap_or_default();
                                let weak_toggle = weak_self.clone();
                                let weak_del = weak_self.clone();
                                let id_toggle = id_str.clone();
                                let id_del = id_str;

                                h_flex()
                                    .mx_3()
                                    .my_1()
                                    .px_2p5()
                                    .py_1p5()
                                    .gap_2()
                                    .rounded(px(6.))
                                    .bg(bg_elevated())
                                    .border_1()
                                    .border_color(if resolved { border_subtle() } else { warning() })
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                Icon::new(if resolved {
                                                    LucideIcon::Check
                                                } else {
                                                    LucideIcon::MessageSquareWarning
                                                })
                                                .size(icon_sm())
                                                .text_color(if resolved { success() } else { warning() }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(if resolved {
                                                        text_muted()
                                                    } else {
                                                        text_primary()
                                                    })
                                                    .child(SharedString::from(note_text)),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "ann-res-{id_toggle}"
                                                )))
                                                .ghost()
                                                .small()
                                                .label(if resolved { "Reopen" } else { "Resolve" })
                                                .on_click(move |_, window, cx| {
                                                    let id_c = id_toggle.clone();
                                                    let _ = weak_toggle.update(cx, |view, cx| {
                                                        if view.annotations.toggle_resolved(&id_c) {
                                                            view.persist_annotations(window, cx);
                                                            cx.notify();
                                                        }
                                                    });
                                                }),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "ann-del-{id_del}"
                                                )))
                                                .ghost()
                                                .small()
                                                .icon(Icon::new(LucideIcon::Trash).size(icon_xs()))
                                                .on_click(move |_, window, cx| {
                                                    let id_c = id_del.clone();
                                                    let _ = weak_del.update(cx, |view, cx| {
                                                        if view.annotations.remove_annotation(&id_c) {
                                                            view.persist_annotations(window, cx);
                                                            cx.notify();
                                                        }
                                                    });
                                                }),
                                            ),
                                    )
                            })
                            .on_add_annotation(cx.listener(
                                |this, range: &DiffLineRange, window, cx| {
                                    let side = match range.side() {
                                        DiffSide::Original => AnnotationSide::Old,
                                        DiffSide::Modified => AnnotationSide::New,
                                    };
                                    this.draft_target = Some((
                                        range.path().to_string(),
                                        range.start() as u32,
                                        side,
                                    ));
                                    this.draft_note_input
                                        .update(cx, |inp, cx| inp.focus(window, cx));
                                    cx.notify();
                                },
                            ))
                            .on_line_click(move |pos: &DiffLinePosition, _, window, cx| {
                                let side = match pos.side() {
                                    DiffSide::Original => AnnotationSide::Old,
                                    DiffSide::Modified => AnnotationSide::New,
                                };
                                let path = pos.path().to_string();
                                let line = pos.line() as u32;
                                let _ = weak_line_click.update(cx, |this, cx| {
                                    this.draft_target = Some((path, line, side));
                                    this.draft_note_input
                                        .update(cx, |inp, cx| inp.focus(window, cx));
                                    cx.notify();
                                });
                            })
                            .into_any_element()
                    }),
            )
            // 1-Click Stage / AI Commit / Merge / Squash / Rebase / Archive Worktree bar
            .when(has_worktree, |el| {
                let strategy = self.merge_strategy;
                el.child(
                    v_flex()
                        .p_2p5()
                        .gap_2()
                        .bg(bg_surface())
                        .border_t_1()
                        .border_color(border_subtle())
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&self.commit_msg_input).cleanable(true)),
                                )
                                .child(
                                    Button::new("rev-ai-commit")
                                        .ghost()
                                        .small()
                                        .icon(LucideIcon::Sparkles)
                                        .tooltip("Generate Commit Message")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if let Some(ref tid) = this.task_id
                                                && let Some(ref cb) = this.on_generate_ai_commit
                                            {
                                                cb(tid.clone(), window, cx);
                                            }
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .flex_wrap()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .children(
                                            [
                                                (MergeStrategy::Merge, "Merge"),
                                                (MergeStrategy::Squash, "Squash"),
                                                (MergeStrategy::Rebase, "Rebase"),
                                            ]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(ix, (st, lbl))| {
                                                Button::new(("merge-strat", ix))
                                                    .small()
                                                    .with_variant(if strategy == st {
                                                        gpui_kit::component::button::ButtonVariant::Primary
                                                    } else {
                                                        gpui_kit::component::button::ButtonVariant::Secondary
                                                    })
                                                    .label(lbl)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.merge_strategy = st;
                                                        cx.notify();
                                                    }))
                                            }),
                                        )
                                        .child(
                                            div()
                                                .w(px(120.))
                                                .child(Input::new(&self.target_branch_input)),
                                        )
                                        .child(
                                            Button::new("rev-archive-toggle")
                                                .ghost()
                                                .small()
                                                .label(if self.archive_after_merge {
                                                    "✓ Archive WT"
                                                } else {
                                                    "Keep WT"
                                                })
                                                .tooltip("Toggle whether to remove the worktree after merge")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.archive_after_merge =
                                                        !this.archive_after_merge;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .when_some(self.busy_label.as_ref(), |el, busy| {
                                            el.child(
                                                div()
                                                    .text_size(text_body())
                                                    .text_color(accent())
                                                    .child(SharedString::from(busy.clone())),
                                            )
                                        })
                                        .child(
                                            Button::new("rev-merge-btn")
                                                .primary()
                                                .small()
                                                .icon(LucideIcon::GitMerge)
                                                .label("Commit & Merge")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if let Some(ref tid) = this.task_id
                                                        && let Some(ref cb) = this.on_merge_worktree
                                                    {
                                                        let target = this
                                                            .target_branch_input
                                                            .read(cx)
                                                            .value()
                                                            .trim()
                                                            .to_string();
                                                        let msg = this
                                                            .commit_msg_input
                                                            .read(cx)
                                                            .value()
                                                            .trim()
                                                            .to_string();
                                                        cb(
                                                            tid.clone(),
                                                            if target.is_empty() {
                                                                this.base_branch.clone()
                                                            } else {
                                                                target
                                                            },
                                                            this.merge_strategy,
                                                            msg,
                                                            this.archive_after_merge,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                })),
                                        )
                                        .child(
                                            Button::new("rev-create-pr")
                                                .secondary()
                                                .small()
                                                .icon(LucideIcon::GitPullRequest)
                                                .label(if self.pr_url.is_some() {
                                                    "Update PR"
                                                } else {
                                                    "Push & PR"
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if let Some(ref tid) = this.task_id
                                                        && let Some(ref cb) = this.on_create_pr
                                                    {
                                                        let msg = this
                                                            .commit_msg_input
                                                            .read(cx)
                                                            .value()
                                                            .trim()
                                                            .to_string();
                                                        cb(tid.clone(), msg, window, cx);
                                                    }
                                                })),
                                        )
                                        .when_some(self.pr_url.clone(), |el, url_open| {
                                            el.child(
                                                Button::new("rev-open-pr-url")
                                                    .secondary()
                                                    .small()
                                                    .icon(LucideIcon::ExternalLink)
                                                    .label("Open PR")
                                                    .on_click(move |_, _, _| {
                                                        let _ = crate::terminal_panel::open_url_in_default_browser(&url_open);
                                                    }),
                                            )
                                            .child(
                                                Button::new("rev-check-pr-ci")
                                                    .secondary()
                                                    .small()
                                                    .icon(LucideIcon::RefreshCw)
                                                    .label("Check CI")
                                                    .tooltip("Inspect GitHub PR CI checks via gh CLI")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        if let Some(ref tid) = this.task_id
                                                            && let Some(ref cb) = this.on_check_pr_ci
                                                        {
                                                            cb(tid.clone(), window, cx);
                                                        }
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("rev-archive-wt")
                                                .danger()
                                                .small()
                                                .icon(LucideIcon::Archive)
                                                .label("Archive Worktree")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if let Some(ref tid) = this.task_id
                                                        && let Some(ref cb) = this.on_archive_worktree
                                                    {
                                                        cb(tid.clone(), window, cx);
                                                    }
                                                })),
                                        ),
                                ),
                        ),
                )
            })
            // Inline PR CI checks banner when `Check CI` has output
            .when_some(self.pr_checks_output.clone(), |el, checks_out| {
                let lower = checks_out.to_ascii_lowercase();
                let has_failure = lower.contains("fail") || lower.contains("error");
                let checks_for_fix = checks_out.clone();
                el.child(
                    v_flex()
                        .px_3()
                        .py_2()
                        .gap_1p5()
                        .bg(bg_elevated())
                        .border_t_1()
                        .border_color(if has_failure { danger() } else { border_subtle() })
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(text_meta())
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(if has_failure { danger() } else { success() })
                                        .child(if has_failure {
                                            "PR CI Checks (Failures Detected)"
                                        } else {
                                            "PR CI Checks"
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .when(has_failure, |row| {
                                            row.child(
                                                Button::new("rev-fix-ci-agent")
                                                    .primary()
                                                    .small()
                                                    .icon(LucideIcon::Sparkles)
                                                    .label("Fix Failed CI with Agent")
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        if let Some(ref tid) = this.task_id
                                                            && let Some(ref cb) = this.on_send_review_prompt
                                                        {
                                                            let clipped: String = checks_for_fix.chars().take(4000).collect();
                                                            cb(
                                                                tid.clone(),
                                                                format!(
                                                                    "The PR CI checks failed with the following output. Investigate the root cause, fix the failures, and verify locally:\n\n```\n{clipped}\n```"
                                                                ),
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("rev-dismiss-ci")
                                                .ghost()
                                                .small()
                                                .icon(LucideIcon::X)
                                                .tooltip("Dismiss CI checks output")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pr_checks_output = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("rev-pr-checks-scroll")
                                .max_h(px(140.))
                                .overflow_y_scroll()
                                .p_2()
                                .rounded(px(4.))
                                .bg(bg_canvas())
                                .font_family(mono_font_family())
                                .text_size(text_meta())
                                .text_color(text_secondary())
                                .child(SharedString::from(checks_out)),
                        ),
                )
            })
    }

    fn render_fan_out_body(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_count = self.selected_fan_out_profiles.len();
        let active_branch = self.fan_out_state.selected_branch.clone();
        let active_diff_entity = active_branch
            .as_ref()
            .and_then(|b| self.fan_out_diff_states.get(b).cloned());

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(bg_canvas())
            // Launch Fan-out Configuration
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .bg(bg_surface())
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
                                    .text_color(accent())
                                    .child("FAN-OUT: COMPARE AGENTS ON PARALLEL WORKTREES"),
                            )
                            .child(
                                div()
                                    .text_size(text_meta())
                                    .text_color(text_muted())
                                    .child(format!("{selected_count} profile(s) selected")),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(self.available_profiles.iter().enumerate().map(|(ix, prof)| {
                                let pid = prof.id.clone();
                                let selected = self.selected_fan_out_profiles.contains(&pid);
                                Button::new(("fanout-prof", ix))
                                    .small()
                                    .with_variant(if selected {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .label(SharedString::from(format!(
                                        "{} [{}]",
                                        prof.name,
                                        prof.tier.label()
                                    )))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.selected_fan_out_profiles.remove(&pid) {
                                            this.selected_fan_out_profiles.insert(pid.clone());
                                        }
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(Textarea::new(&self.fan_out_prompt_input))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_secondary())
                                            .child("Base:"),
                                    )
                                    .child(div().w(px(120.)).child(Input::new(&self.fan_out_base_input))),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .when(!self.fan_out_state.branches.is_empty(), |el| {
                                        el.child(
                                            Button::new("fanout-compare-btn")
                                                .secondary()
                                                .small()
                                                .icon(LucideIcon::GitCompare)
                                                .label("Compare Diffs")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if let Some(ref cb) = this.on_compare_fan_out {
                                                        cb(
                                                            this.fan_out_state.branches.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("fanout-launch-btn")
                                            .primary()
                                            .small()
                                            .icon(LucideIcon::Play)
                                            .label("Launch Fan-out")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let prompt = this
                                                    .fan_out_prompt_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                let base = this
                                                    .fan_out_base_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                let ids: Vec<String> = this
                                                    .available_profiles
                                                    .iter()
                                                    .filter(|p| {
                                                        this.selected_fan_out_profiles
                                                            .contains(&p.id)
                                                    })
                                                    .map(|p| p.id.clone())
                                                    .collect();
                                                if !prompt.is_empty()
                                                    && !ids.is_empty()
                                                    && let Some(ref cb) = this.on_launch_fan_out
                                                {
                                                    this.fan_out_state.running = true;
                                                    cb(
                                                        prompt,
                                                        if base.is_empty() {
                                                            "main".to_string()
                                                        } else {
                                                            base
                                                        },
                                                        ids,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            })),
                                    ),
                            ),
                    ),
            )
            // Parallel Branches Comparison Strip + Winner Picker
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(!self.fan_out_state.branches.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .p_2()
                                .gap_2()
                                .bg(bg_rail())
                                .border_b_1()
                                .border_color(border_subtle())
                                .flex_wrap()
                                .children(self.fan_out_state.branches.iter().enumerate().map(
                                    |(ix, branch)| {
                                        let is_sel =
                                            active_branch.as_deref() == Some(branch.branch.as_str());
                                        let diff_entry = self
                                            .fan_out_state
                                            .diffs
                                            .iter()
                                            .find(|d| d.branch == branch.branch);
                                        let stats = diff_entry
                                            .map(|d| {
                                                format!(
                                                    "+{} -{} ({} files)",
                                                    d.diff.additions,
                                                    d.diff.deletions,
                                                    d.diff.files_changed
                                                )
                                            })
                                            .unwrap_or_else(|| "pending diff".to_string());
                                        let b_select = branch.branch.clone();
                                        let b_win = branch.branch.clone();
                                        let base_target = branch.base_branch.clone();

                                        h_flex()
                                            .id(("fan-branch-card", ix))
                                            .px_2p5()
                                            .py_1p5()
                                            .gap_2()
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .bg(if is_sel { accent_bg() } else { bg_surface() })
                                            .border_1()
                                            .border_color(if is_sel {
                                                accent()
                                            } else {
                                                border_subtle()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.fan_out_state.select_branch(&b_select);
                                                cx.notify();
                                            }))
                                            .child(
                                                v_flex()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_size(text_body())
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(text_primary())
                                                            .child(SharedString::from(
                                                                branch.agent_profile_id.clone(),
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(text_badge())
                                                            .text_color(text_muted())
                                                            .child(SharedString::from(stats)),
                                                    ),
                                            )
                                            .child(
                                                Button::new(("fan-pick-win", ix))
                                                    .primary()
                                                    .small()
                                                    .icon(LucideIcon::GitMerge)
                                                    .label("Pick Winner & Merge")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            if let Some(ref cb) =
                                                                this.on_pick_winner
                                                            {
                                                                cb(
                                                                    b_win.clone(),
                                                                    this.merge_strategy,
                                                                    base_target.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    )),
                                            )
                                    },
                                )),
                        )
                    })
                    .when(self.fan_out_diff_states.len() >= 2, |el| {
                        let sbs = self.fan_out_side_by_side;
                        el.child(
                            h_flex()
                                .px_3()
                                .py_1()
                                .justify_end()
                                .border_b_1()
                                .border_color(border_subtle())
                                .child(
                                    Button::new("fan-toggle-sbs")
                                        .small()
                                        .with_variant(if sbs {
                                            gpui_kit::component::button::ButtonVariant::Primary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        })
                                        .label(if sbs {
                                            "Side-by-Side: On"
                                        } else {
                                            "Compare Side-by-Side"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.fan_out_side_by_side = !this.fan_out_side_by_side;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(if self.fan_out_side_by_side && self.fan_out_diff_states.len() >= 2 {
                                let pair: Vec<(String, Entity<DiffState>)> = self
                                    .fan_out_state
                                    .branches
                                    .iter()
                                    .filter_map(|b| {
                                        self.fan_out_diff_states
                                            .get(&b.branch)
                                            .map(|ds| (b.agent_profile_id.clone(), ds.clone()))
                                    })
                                    .take(2)
                                    .collect();
                                h_flex()
                                    .size_full()
                                    .gap_2()
                                    .children(pair.into_iter().map(|(label, ds)| {
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .h_full()
                                            .border_1()
                                            .border_color(border_subtle())
                                            .rounded(px(6.))
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .py_1()
                                                    .bg(bg_rail())
                                                    .border_b_1()
                                                    .border_color(border_subtle())
                                                    .text_size(text_body())
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text_primary())
                                                    .child(SharedString::from(label)),
                                            )
                                            .child(Diff::new(&ds).flex_1().w_full())
                                    }))
                                    .into_any_element()
                            } else if let Some(ds) = active_diff_entity {
                                Diff::new(&ds).h_full().w_full().into_any_element()
                            } else {
                                v_flex()
                                    .size_full()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .text_size(text_body())
                                            .text_color(text_muted())
                                            .child(if self.fan_out_state.branches.is_empty() {
                                                "Select 2-3 profiles above and launch a Fan-out run to compare parallel agent solutions."
                                            } else {
                                                "Click 'Compare Diffs' above to inspect side-by-side worktree diffs."
                                            }),
                                    )
                                    .into_any_element()
                            }),
                    ),
            )
    }
}

impl Render for AgentReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_review = self.active_subtab == ReviewSubTab::DiffReview;

        v_flex()
            .size_full()
            .min_h_0()
            .bg(bg_canvas())
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .bg(bg_rail())
                    .border_b_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("subtab-diff-review")
                                    .small()
                                    .with_variant(if is_review {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .icon(LucideIcon::FileDiff)
                                    .label("Worktree Diff Review")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_subtab = ReviewSubTab::DiffReview;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("subtab-fan-out")
                                    .small()
                                    .with_variant(if !is_review {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .icon(LucideIcon::GitCompare)
                                    .label("Compare Agents (Fan-out)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_subtab = ReviewSubTab::CompareFanOut;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(text_body())
                            .text_color(text_muted())
                            .truncate()
                            .child(SharedString::from(self.task_title.clone())),
                    ),
            )
            .child(if is_review {
                self.render_diff_review_body(window, cx).into_any_element()
            } else {
                self.render_fan_out_body(window, cx).into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_annotation_model_adds_toggles_deletes_and_formats() {
        let mut model = ReviewAnnotationModel::default();
        assert!(model.add_annotation("src/lib.rs".into(), 10, AnnotationSide::New, "   ".into()).is_none());

        let a1 = model
            .add_annotation(
                "src/auth.rs".into(),
                42,
                AnnotationSide::New,
                "Check JWT expiry".into(),
            )
            .unwrap();
        let a2 = model
            .add_annotation(
                "src/main.rs".into(),
                7,
                AnnotationSide::Old,
                "Keep error log".into(),
            )
            .unwrap();
        assert_eq!(model.unresolved_count(), 2);

        let prompt = model.build_agent_prompt();
        assert!(prompt.contains("src/auth.rs:42"));
        assert!(prompt.contains("Check JWT expiry"));
        assert!(prompt.contains("src/main.rs:7"));

        assert!(model.toggle_resolved(&a1.id));
        assert_eq!(model.unresolved_count(), 1);
        let prompt2 = model.build_agent_prompt();
        assert!(!prompt2.contains("Check JWT expiry"));
        assert!(prompt2.contains("Keep error log"));

        assert!(model.remove_annotation(&a2.id));
        assert_eq!(model.unresolved_count(), 0);
        assert!(model.build_agent_prompt().is_empty());
    }

    #[test]
    fn fan_out_comparison_state_tracks_selected_branch_and_diffs() {
        let mut st = FanOutComparisonState::default();
        let b1 = FanOutBranchInfo {
            task_id: "t1".into(),
            thread_id: "th1".into(),
            agent_profile_id: "claude-pty".into(),
            branch: "fanout/g1/0-claude".into(),
            base_branch: "main".into(),
            worktree_path: PathBuf::from("d:/wt/0"),
        };
        let b2 = FanOutBranchInfo {
            task_id: "t2".into(),
            thread_id: "th2".into(),
            agent_profile_id: "codex-pty".into(),
            branch: "fanout/g1/1-codex".into(),
            base_branch: "main".into(),
            worktree_path: PathBuf::from("d:/wt/1"),
        };
        st.set_branches("g1".into(), vec![b1.clone(), b2.clone()]);
        assert_eq!(st.selected_branch.as_deref(), Some("fanout/g1/0-claude"));

        let diffs = vec![
            FanOutDiffEntry {
                task_id: "t1".into(),
                agent_profile_id: "claude-pty".into(),
                branch: b1.branch.clone(),
                base_branch: "main".into(),
                worktree_path: b1.worktree_path.clone(),
                diff: WorktreeDiffSummary {
                    base_ref: "main".into(),
                    files_changed: 1,
                    additions: 10,
                    deletions: 2,
                    raw_patch: String::new(),
                    changed_files: vec![],
                },
            },
            FanOutDiffEntry {
                task_id: "t2".into(),
                agent_profile_id: "codex-pty".into(),
                branch: b2.branch.clone(),
                base_branch: "main".into(),
                worktree_path: b2.worktree_path.clone(),
                diff: WorktreeDiffSummary {
                    base_ref: "main".into(),
                    files_changed: 2,
                    additions: 24,
                    deletions: 5,
                    raw_patch: String::new(),
                    changed_files: vec![],
                },
            },
        ];
        st.set_diffs(diffs);
        assert!(st.select_branch("fanout/g1/1-codex"));
        assert!(!st.select_branch("nonexistent"));
        let sel = st.selected_diff().unwrap();
        assert_eq!(sel.agent_profile_id, "codex-pty");
        assert_eq!(sel.diff.additions, 24);
    }
}
