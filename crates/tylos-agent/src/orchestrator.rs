//! Multi-agent fan-out orchestration (1 prompt -> N parallel worktrees -> diff
//! comparison -> winner merge & loser cleanup) and inline diff review prompt formatting.

use crate::driver::{AgentEventBus, AgentProfile, AgentSessionContext, AgentSessionHandle};
use crate::start_agent_session;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::JoinHandle;
use tylos_ai::{DiagnosticsCache, HardwareProfile, ManagedSidecar};
use tylos_git::{
    MergeStrategy, WorktreeDiffSummary, WorktreeSetupOptions, commit as git_commit,
    create_worktree, default_worktree_path, diff_worktree_vs_base, has_staged_changes,
    list_worktrees, local_worktree_path, merge_worktree_branch, prune_worktrees, remove_worktree,
    stage_all_safe_for_agent, worktree_status_summary,
};
use tylos_lsp::LspManager;
use tylos_workspace::{
    AnnotationSide, McpServerConfig, PermissionPolicyConfig, ReviewAnnotation, WorktreeRootMode,
};

static FAN_OUT_SEQ: AtomicU64 = AtomicU64::new(1);

fn sanitize_branch_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(24));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 24 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "agent".to_string()
    } else {
        trimmed
    }
}

/// Serializable descriptor of a single branch in a fan-out run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutBranchInfo {
    pub task_id: String,
    pub thread_id: String,
    pub agent_profile_id: String,
    pub branch: String,
    pub base_branch: String,
    pub worktree_path: PathBuf,
}

/// Live fan-out branch pairing metadata with its running `AgentSessionHandle`.
pub struct FanOutBranch {
    pub info: FanOutBranchInfo,
    pub handle: Arc<dyn AgentSessionHandle>,
}

/// Active multi-agent fan-out run across N isolated git worktrees.
pub struct FanOutRun {
    pub group_id: String,
    pub repo_root: PathBuf,
    pub base_ref: String,
    pub branches: Vec<FanOutBranch>,
    pub prompt_tasks: Vec<JoinHandle<Result<()>>>,
}

impl FanOutRun {
    pub fn branch_infos(&self) -> Vec<FanOutBranchInfo> {
        self.branches.iter().map(|b| b.info.clone()).collect()
    }

    /// Awaits completion of all spawned prompt turns across every fan-out branch.
    pub async fn wait_all_prompts(&mut self) -> Vec<Result<()>> {
        let mut results = Vec::with_capacity(self.prompt_tasks.len());
        for task in self.prompt_tasks.drain(..) {
            match task.await {
                Ok(res) => results.push(res),
                Err(join_err) => results.push(Err(anyhow::anyhow!("fan-out task panicked: {join_err}"))),
            }
        }
        results
    }

    /// Stops all live agent sessions (releasing Windows directory locks before cleanup).
    pub async fn stop_all(&self) {
        for b in &self.branches {
            let _ = b.handle.stop().await;
        }
    }

    /// Computes [`WorktreeDiffSummary`] per fan-out branch relative to `base_branch`.
    pub fn compare_diffs(&self) -> Result<Vec<FanOutDiffEntry>> {
        let infos = self.branch_infos();
        compare_fan_out_diffs(&infos)
    }

    /// Stops all sessions, merges `winner_branch` into `target_branch`, and removes/prunes losers.
    pub async fn pick_winner(
        &self,
        target_branch: &str,
        winner_branch: &str,
        strategy: MergeStrategy,
        commit_message: Option<&str>,
        remove_winner_worktree: bool,
    ) -> Result<FanOutWinnerOutcome> {
        self.stop_all().await;
        let infos = self.branch_infos();
        pick_fan_out_winner(
            &self.repo_root,
            target_branch,
            winner_branch,
            &infos,
            strategy,
            commit_message,
            remove_winner_worktree,
        )
    }
}

/// Configuration for [`launch_fan_out`].
#[derive(Clone)]
pub struct FanOutLaunchOptions {
    pub worktree_root_mode: WorktreeRootMode,
    pub setup: WorktreeSetupOptions,
    pub mcp_servers: Vec<McpServerConfig>,
    pub sidecar: Option<ManagedSidecar>,
    pub hardware: Option<HardwareProfile>,
    pub permission_policy: PermissionPolicyConfig,
    pub lsp_manager: Option<Arc<LspManager>>,
    pub diagnostics_cache: Option<DiagnosticsCache>,
    pub model_override: Option<String>,
}

impl Default for FanOutLaunchOptions {
    fn default() -> Self {
        Self {
            worktree_root_mode: WorktreeRootMode::AppDataShort,
            setup: WorktreeSetupOptions::default(),
            mcp_servers: Vec::new(),
            sidecar: None,
            hardware: None,
            permission_policy: PermissionPolicyConfig::default(),
            lsp_manager: None,
            diagnostics_cache: None,
            model_override: None,
        }
    }
}

/// Diff comparison entry for one branch in a fan-out run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutDiffEntry {
    pub task_id: String,
    pub agent_profile_id: String,
    pub branch: String,
    pub base_branch: String,
    pub worktree_path: PathBuf,
    pub diff: WorktreeDiffSummary,
}

/// Result returned by [`pick_fan_out_winner`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanOutWinnerOutcome {
    pub winner_branch: String,
    pub merged_sha: String,
    pub removed_branches: Vec<String>,
}

/// Launches `prompt` across `profiles.len()` parallel git worktrees and agent sessions.
pub async fn launch_fan_out(
    repo_root: &Path,
    base_ref: &str,
    prompt: &str,
    profiles: &[AgentProfile],
    event_bus: AgentEventBus,
    options: FanOutLaunchOptions,
) -> Result<FanOutRun> {
    if profiles.is_empty() {
        bail!("launch_fan_out requires at least one agent profile");
    }
    let trimmed_prompt = prompt.trim();
    if trimmed_prompt.is_empty() {
        bail!("launch_fan_out prompt cannot be empty");
    }

    let seq = FAN_OUT_SEQ.fetch_add(1, Ordering::Relaxed);
    let group_id = format!("fan-{}-{seq}", std::process::id());
    let mut branches = Vec::with_capacity(profiles.len());
    let mut prompt_tasks = Vec::with_capacity(profiles.len());

    for (idx, profile) in profiles.iter().enumerate() {
        let short_id = format!("f{seq}-{idx}-{}", sanitize_branch_segment(&profile.id));
        let branch_name = format!("fanout/{group_id}/{idx}-{}", sanitize_branch_segment(&profile.id));
        let target_dir = match options.worktree_root_mode {
            WorktreeRootMode::AppDataShort => default_worktree_path(repo_root, &short_id),
            WorktreeRootMode::RepoLocalDotTylos => local_worktree_path(repo_root, &short_id),
        };

        let wt_info = match create_worktree(
            repo_root,
            &branch_name,
            Some(base_ref),
            Some(&target_dir),
            &options.setup,
        ) {
            Ok(info) => info,
            Err(err) => {
                // Roll back previously created worktrees & sessions on partial setup failure.
                for created in &branches {
                    let b: &FanOutBranch = created;
                    let _ = b.handle.stop().await;
                    let _ = remove_worktree(repo_root, &b.info.worktree_path, true, Some(&b.info.branch));
                }
                let _ = prune_worktrees(repo_root);
                return Err(err).with_context(|| {
                    format!(
                        "failed to create fan-out worktree for profile '{}'",
                        profile.id
                    )
                });
            }
        };

        let task_id = format!("{group_id}-task-{idx}");
        let thread_id = format!("{group_id}-thread-{idx}");
        let mut ctx = AgentSessionContext::new(
            task_id.clone(),
            thread_id.clone(),
            wt_info.path.clone(),
            profile.clone(),
            event_bus.clone(),
        );
        ctx.mcp_servers = options.mcp_servers.clone();
        ctx.sidecar = options.sidecar.clone();
        ctx.hardware = options.hardware.clone();
        ctx.permission_policy = options.permission_policy.clone();
        ctx.lsp_manager = options.lsp_manager.clone();
        ctx.diagnostics_cache = options.diagnostics_cache.clone();
        ctx.model_override = options.model_override.clone();

        let handle = match start_agent_session(ctx).await {
            Ok(h) => h,
            Err(err) => {
                let _ = remove_worktree(repo_root, &wt_info.path, true, Some(&branch_name));
                for created in &branches {
                    let b: &FanOutBranch = created;
                    let _ = b.handle.stop().await;
                    let _ = remove_worktree(repo_root, &b.info.worktree_path, true, Some(&b.info.branch));
                }
                let _ = prune_worktrees(repo_root);
                return Err(err).with_context(|| {
                    format!(
                        "failed to start fan-out agent session for profile '{}'",
                        profile.id
                    )
                });
            }
        };

        let info = FanOutBranchInfo {
            task_id,
            thread_id,
            agent_profile_id: profile.id.clone(),
            branch: branch_name,
            base_branch: base_ref.to_string(),
            worktree_path: wt_info.path,
        };

        let h_prompt = Arc::clone(&handle);
        let p_owned = trimmed_prompt.to_string();
        let jh = tokio::spawn(async move { h_prompt.send_prompt(&p_owned).await });
        prompt_tasks.push(jh);

        branches.push(FanOutBranch { info, handle });
    }

    Ok(FanOutRun {
        group_id,
        repo_root: repo_root.to_path_buf(),
        base_ref: base_ref.to_string(),
        branches,
        prompt_tasks,
    })
}

/// Computes `WorktreeDiffSummary` for each branch in a fan-out group.
pub fn compare_fan_out_diffs(branches: &[FanOutBranchInfo]) -> Result<Vec<FanOutDiffEntry>> {
    let mut entries = Vec::with_capacity(branches.len());
    for b in branches {
        let diff = diff_worktree_vs_base(&b.worktree_path, &b.base_branch).with_context(|| {
            format!(
                "failed to diff fan-out branch '{}' at {}",
                b.branch,
                b.worktree_path.display()
            )
        })?;
        entries.push(FanOutDiffEntry {
            task_id: b.task_id.clone(),
            agent_profile_id: b.agent_profile_id.clone(),
            branch: b.branch.clone(),
            base_branch: b.base_branch.clone(),
            worktree_path: b.worktree_path.clone(),
            diff,
        });
    }
    Ok(entries)
}

/// Merges the winning fan-out branch into `target_branch` via `merge_worktree_branch`,
/// removes all loser worktrees & branches (and optionally the winner worktree), and prunes.
pub fn pick_fan_out_winner(
    repo_root: &Path,
    target_branch: &str,
    winner_branch: &str,
    all_branches: &[FanOutBranchInfo],
    strategy: MergeStrategy,
    commit_message: Option<&str>,
    remove_winner_worktree: bool,
) -> Result<FanOutWinnerOutcome> {
    let winner = all_branches
        .iter()
        .find(|b| b.branch == winner_branch)
        .ok_or_else(|| {
            anyhow::anyhow!("winner branch '{winner_branch}' is not in fan-out branch list")
        })?;

    // Tier 1 ACP / Tier 3 NativeAi / Tier 2 PTY agents often modify or create files
    // inside their linked worktree without running `git commit`. Auto-stage and commit
    // any uncommitted/untracked changes in the winner worktree before merging so winner
    // work is never lost during merge or subsequent worktree removal.
    let winner_wt_path = list_worktrees(repo_root)?
        .into_iter()
        .find(|w| !w.is_bare && w.branch.as_deref() == Some(winner.branch.as_str()))
        .map(|w| w.path)
        .unwrap_or_else(|| winner.worktree_path.clone());
    if winner_wt_path.exists() {
        let status = worktree_status_summary(&winner_wt_path, None)?;
        if status.dirty_files > 0 {
            stage_all_safe_for_agent(&winner_wt_path)?;
            if has_staged_changes(&winner_wt_path)? {
                let auto_msg = commit_message
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("chore(agent): apply fan-out winner changes");
                let _ = git_commit(&winner_wt_path, auto_msg)?;
            }
        }
    }

    let merged_sha = merge_worktree_branch(
        repo_root,
        &winner.branch,
        target_branch,
        strategy,
        commit_message,
    )?;

    let mut removed_branches = Vec::new();
    let mut cleanup_errors = Vec::new();
    for b in all_branches {
        if b.branch == winner.branch && !remove_winner_worktree {
            continue;
        }
        match remove_worktree(repo_root, &b.worktree_path, true, Some(&b.branch)) {
            Ok(()) => removed_branches.push(b.branch.clone()),
            Err(err) => cleanup_errors.push(format!("{}: {err}", b.branch)),
        }
    }

    let _ = prune_worktrees(repo_root);
    if !cleanup_errors.is_empty() {
        bail!(
            "failed to remove one or more fan-out worktrees: {}",
            cleanup_errors.join("; ")
        );
    }

    Ok(FanOutWinnerOutcome {
        winner_branch: winner.branch.clone(),
        merged_sha,
        removed_branches,
    })
}

/// Formats unresolved inline diff review annotations into a structured follow-up prompt
/// suitable for `"Send Review Comments to Agent"`.
pub fn format_review_comments_prompt(annotations: &[ReviewAnnotation]) -> String {
    let unresolved: Vec<&ReviewAnnotation> =
        annotations.iter().filter(|a| !a.resolved).collect();
    if unresolved.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "Please address the following inline diff review comments and update the code accordingly:\n",
    );
    for (idx, ann) in unresolved.iter().enumerate() {
        let side_label = match ann.side {
            AnnotationSide::Old => "old",
            AnnotationSide::New => "new",
        };
        let note = ann.note.trim();
        out.push_str(&format!(
            "\n{}. `{}:{}` ({}): {}",
            idx + 1,
            ann.file_path,
            ann.line,
            side_label,
            note
        ));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::AgentTier;
    use std::collections::HashMap;
    use std::fs;
    use std::process::Command;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tylos_ai::{LlmProviderConfig, LlmProviderKind};
    use tylos_git::list_worktrees;

    #[cfg(windows)]
    use std::os::windows::process::CommandExt;

    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn run_git(cwd: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(cwd).args(args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_temp_repo(prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_fanout_{prefix}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.email", "test@tylos.dev"]);
        run_git(&dir, &["config", "user.name", "Tylos Test"]);
        fs::write(dir.join("lib.rs"), "pub fn value() -> i32 { 1 }\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", "init"]);
        dir
    }

    async fn spawn_two_agent_mock_llm() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut hend = None;
                    let mut clen = 0usize;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if hend.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            hend = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    clen = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(h) = hend
                            && buf.len() >= h + clen
                        {
                            break;
                        }
                    }
                    let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"Acknowledged prompt\"}}]}\n\n";
                    let done = "data: [DONE]\n\n";
                    let body = format!("{chunk}{done}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn fan_out_launches_compares_merges_winner_and_cleans_losers() {
        let repo = init_temp_repo("run");
        let llm_url = spawn_two_agent_mock_llm().await;

        let make_profile = |id: &str| AgentProfile {
            id: id.to_string(),
            name: id.to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: vec![],
            env: HashMap::new(),
            llm_config: Some(LlmProviderConfig {
                kind: LlmProviderKind::OpenAiCompatible,
                base_url: llm_url.clone(),
                api_key: None,
                model: "mock".to_string(),
                temperature: Some(0.0),
                max_tokens: None,
                keep_alive_secs: 30,
            }),
            is_builtin: false,
            available_hint: None,
        };

        let profiles = vec![make_profile("agent-a"), make_profile("agent-b")];
        let bus = AgentEventBus::new(128);
        let opts = FanOutLaunchOptions {
            worktree_root_mode: WorktreeRootMode::RepoLocalDotTylos,
            ..Default::default()
        };

        let mut run = launch_fan_out(&repo, "main", "Update value()", &profiles, bus, opts)
            .await
            .unwrap();
        assert_eq!(run.branches.len(), 2);

        let prompt_results = run.wait_all_prompts().await;
        assert!(prompt_results.iter().all(|r| r.is_ok()));

        // Simulate distinct worktree changes + commits on both branches
        let wt_a = run.branches[0].info.worktree_path.clone();
        let wt_b = run.branches[1].info.worktree_path.clone();
        fs::write(wt_a.join("lib.rs"), "pub fn value() -> i32 { 10 }\n").unwrap();
        run_git(&wt_a, &["add", "."]);
        run_git(&wt_a, &["commit", "-m", "agent-a solution"]);

        fs::write(wt_b.join("lib.rs"), "pub fn value() -> i32 { 20 }\n").unwrap();
        fs::write(wt_b.join("extra.txt"), "bonus file\n").unwrap();
        run_git(&wt_b, &["add", "."]);
        run_git(&wt_b, &["commit", "-m", "agent-b solution"]);

        let diffs = run.compare_diffs().unwrap();
        assert_eq!(diffs.len(), 2);
        assert_eq!(diffs[0].diff.files_changed, 1);
        assert_eq!(diffs[1].diff.files_changed, 2);
        assert!(diffs[1].diff.raw_patch.contains("bonus file"));

        // Pick branch B as winner and remove all fan-out worktrees
        let winner_branch = run.branches[1].info.branch.clone();
        let loser_branch = run.branches[0].info.branch.clone();
        let outcome = run
            .pick_winner("main", &winner_branch, MergeStrategy::Merge, None, true)
            .await
            .unwrap();

        assert_eq!(outcome.winner_branch, winner_branch);
        assert_eq!(outcome.removed_branches.len(), 2);
        assert!(outcome.removed_branches.contains(&loser_branch));

        // Verify main now has branch B's code and only the main worktree remains
        let main_lib = fs::read_to_string(repo.join("lib.rs")).unwrap();
        assert!(main_lib.contains("20"));
        assert!(repo.join("extra.txt").is_file());
        let remaining_wts = list_worktrees(&repo).unwrap();
        assert_eq!(remaining_wts.len(), 1);
        assert!(remaining_wts[0].is_main);

        let _ = fs::remove_dir_all(repo);
    }

    #[test]
    fn formats_only_unresolved_review_annotations() {
        let annotations = vec![
            ReviewAnnotation {
                id: "1".to_string(),
                file_path: "src/auth.rs".to_string(),
                line: 42,
                side: AnnotationSide::New,
                note: "Validate token expiry".to_string(),
                resolved: false,
                created_at_unix: 1,
                ..Default::default()
            },
            ReviewAnnotation {
                id: "2".to_string(),
                file_path: "src/old.rs".to_string(),
                line: 7,
                side: AnnotationSide::Old,
                note: "Already fixed".to_string(),
                resolved: true,
                created_at_unix: 2,
                ..Default::default()
            },
            ReviewAnnotation {
                id: "3".to_string(),
                file_path: "src/lib.rs".to_string(),
                line: 10,
                side: AnnotationSide::Old,
                note: "Restore error context".to_string(),
                resolved: false,
                created_at_unix: 3,
                ..Default::default()
            },
        ];

        let prompt = format_review_comments_prompt(&annotations);
        assert!(prompt.contains("1. `src/auth.rs:42` (new): Validate token expiry"));
        assert!(prompt.contains("2. `src/lib.rs:10` (old): Restore error context"));
        assert!(!prompt.contains("Already fixed"));

        let empty = format_review_comments_prompt(&annotations[1..2]);
        assert!(empty.is_empty());
    }
}
