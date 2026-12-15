//! Multi-repository Git inspection, hunk-level staging, and CLI sync engine for Tylos.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tylos_workspace::{WorkspaceRoot, dunce_canonicalize};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub mod checkpoint;
pub mod pipelines;
pub mod pr;
pub mod worktree;
pub use checkpoint::{
    CheckpointSnapshot, create_checkpoint, list_checkpoints, restore_checkpoint,
};
pub use pipelines::{
    ForgePipelinesSnapshot, GitForgeRemote, MergeRequestSummary, PipelineAction, PipelineJob,
    PipelineRun, PipelineStage, PipelineStatus, detect_git_forge_remote, fetch_forge_pipelines,
    fetch_pipeline_job_log, fetch_pipeline_stages, format_failed_job_prompt,
    group_jobs_into_stages, parse_git_remote_url, resolve_forge_token, strip_ansi_escape_codes,
    trigger_pipeline_action,
};
pub use pr::{
    GithubIssueItem, PrCheckEntry, PrChecksReport, PrCreateOptions, PrInfo, inspect_pr_checks,
    inspect_pr_checks_detailed, is_gh_cli_available, list_github_issues, push_and_create_pr,
    push_branch_upstream,
};
pub use worktree::{
    MergeStrategy, MultiRepoWorktreeEntry, MultiRepoWorktreeSet, WorktreeCleanupCandidate,
    WorktreeDiffSummary, WorktreeInfo, WorktreeSetupOptions, WorktreeStatusSummary,
    apply_sparse_checkout, create_multi_repo_worktrees, create_worktree, default_worktree_path,
    diff_worktree_vs_base, list_worktrees, local_worktree_path, measure_dir_size_no_reparse,
    merge_worktree_branch, prune_worktrees, remove_multi_repo_worktrees, remove_worktree,
    scan_worktree_cleanup_candidates, worktree_status_summary,
};

/// Git working tree or index status for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

impl FileStatus {
    /// Compact 1-character Git status badge (`M`, `A`, `D`, `R`, `?`, `!`).
    pub fn badge(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "?",
            Self::Conflicted => "!",
        }
    }
}

/// A changed file entry in either the index (staged) or working tree (unstaged).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
}

/// Local branch descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub is_current: bool,
}

/// Summary of a recent commit in repository history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitEntry {
    pub short_id: String,
    pub summary: String,
    pub author: String,
    pub timestamp: i64,
    pub is_merge: bool,
}

/// Summary of a Git repository inside the active workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSummary {
    pub name: String,
    pub root: PathBuf,
    pub branch: String,
    pub ahead: usize,
    pub behind: usize,
    pub staged_count: usize,
    pub unstaged_count: usize,
}

/// A Git stash entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StashEntry {
    pub index: usize,
    pub reference: String,
    pub message: String,
}

/// Git gutter change classification for a line or range in the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GutterLineKind {
    Added,
    Modified,
    Deleted,
}

/// Zero-based line range `[start_line, end_line)` for editor gutter marks.
/// When `kind == GutterLineKind::Deleted`, `start_line == end_line` marks a deletion boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GutterLineRange {
    pub start_line: u32,
    pub end_line: u32,
    pub kind: GutterLineKind,
}

/// Git blame summary for a single source line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameInfo {
    pub short_sha: String,
    pub author: String,
    pub timestamp: i64,
    pub summary: String,
}

/// Complete live snapshot of a repository for the Source Control panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoState {
    pub summary: RepoSummary,
    pub staged: Vec<ChangedFile>,
    pub unstaged: Vec<ChangedFile>,
    pub branches: Vec<BranchInfo>,
    pub recent_commits: Vec<CommitEntry>,
    pub stashes: Vec<StashEntry>,
}

/// A single diff hunk suitable for hunk-level staging or AI prompt extraction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub index: usize,
    pub header: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub patch: String,
    pub apply_patch: String,
}

/// Full unified diff for one file plus parsed hunks for interactive staging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub rel_path: String,
    pub staged: bool,
    pub raw_patch: String,
    pub hunks: Vec<DiffHunk>,
}

/// Raw diff collected for AI commit message generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiDiffSource {
    pub from_staged: bool,
    pub raw_diff: String,
    pub untracked_files: Vec<String>,
}

pub(crate) fn git_cmd_with_locks(repo_root: &Path, readonly: bool) -> Command {
    let mut cmd = Command::new("git");
    if readonly {
        cmd.arg("--no-optional-locks");
    }
    cmd.arg("-C")
        .arg(repo_root)
        .arg("-c")
        .arg("core.quotepath=false");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

pub(crate) fn git_cmd(repo_root: &Path) -> Command {
    git_cmd_with_locks(repo_root, false)
}

fn run_git_inner(repo_root: &Path, args: &[&str], readonly: bool) -> Result<String> {
    let output = git_cmd_with_locks(repo_root, readonly)
        .args(args)
        .output()
        .with_context(|| format!("failed to execute git {:?}", args))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let msg = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        bail!("git {:?} failed: {}", args, msg);
    }
    Ok(if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    })
}

pub(crate) fn run_git(repo_root: &Path, args: &[&str]) -> Result<String> {
    run_git_inner(repo_root, args, false)
}

pub(crate) fn run_git_readonly(repo_root: &Path, args: &[&str]) -> Result<String> {
    run_git_inner(repo_root, args, true)
}

pub(crate) fn run_git_with_stdin(repo_root: &Path, args: &[&str], stdin_data: &str) -> Result<String> {
    let mut child = git_cmd(repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git {:?}", args))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data.as_bytes())?;
    }

    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let msg = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        bail!("git {:?} failed: {}", args, msg);
    }
    Ok(stdout)
}

/// Discovers deduplicated Git repository roots across workspace roots (and direct child repos).
pub fn discover_repos(roots: &[WorkspaceRoot]) -> Vec<PathBuf> {
    let mut repos = Vec::new();
    for root in roots {
        if !root.path.exists() {
            continue;
        }
        if root.path.join(".git").exists() {
            let canon = dunce_canonicalize(&root.path);
            if !repos.contains(&canon) {
                repos.push(canon);
            }
            continue;
        }
        if let Ok(entries) = fs::read_dir(&root.path) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p.join(".git").exists() {
                    let canon = dunce_canonicalize(&p);
                    if !repos.contains(&canon) {
                        repos.push(canon);
                    }
                }
            }
        }
    }
    repos
}

/// Concurrently inspects all discovered Git repositories, preserving input order.
pub fn inspect_repos_parallel(roots: &[PathBuf]) -> Vec<RepoState> {
    if roots.is_empty() {
        return Vec::new();
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = roots
            .iter()
            .map(|root| {
                scope.spawn(move || match inspect_repo(root) {
                    Ok(state) => state,
                    Err(err) => {
                        eprintln!(
                            "[tylos-git] failed to inspect {}: {err}",
                            root.display()
                        );
                        fallback_repo_state(root)
                    }
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|h| h.join().expect("repo inspection thread panicked"))
            .collect()
    })
}

fn fallback_repo_state(repo_root: &Path) -> RepoState {
    let name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo")
        .to_string();
    RepoState {
        summary: RepoSummary {
            name,
            root: repo_root.to_path_buf(),
            branch: "error".to_string(),
            ahead: 0,
            behind: 0,
            staged_count: 0,
            unstaged_count: 0,
        },
        staged: Vec::new(),
        unstaged: Vec::new(),
        branches: Vec::new(),
        recent_commits: Vec::new(),
        stashes: Vec::new(),
    }
}

/// Inspects a Git repository using native Git Porcelain v2 (`git status`, `for-each-ref`, `log`).
pub fn inspect_repo(repo_root: &Path) -> Result<RepoState> {
    let name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo")
        .to_string();

    let status_out = run_git_readonly(
        repo_root,
        &["status", "--porcelain=v2", "--branch", "-uall", "--no-renames"],
    )?;

    let mut branch = String::from("HEAD");
    let mut ahead = 0usize;
    let mut behind = 0usize;
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();

    for line in status_out.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            let head_val = rest.trim();
            if head_val == "(detached)" {
                let sha = run_git_readonly(repo_root, &["rev-parse", "--short", "HEAD"])
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| "HEAD".to_string());
                branch = format!("detached@{sha}");
            } else {
                branch = head_val.to_string();
            }
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for part in rest.split_whitespace() {
                if let Some(a) = part.strip_prefix('+') {
                    ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = part.strip_prefix('-') {
                    behind = b.parse().unwrap_or(0);
                }
            }
        } else if line.starts_with("1 ") {
            let mut parts = line.splitn(9, ' ');
            let _rec = parts.next();
            let xy = parts.next().unwrap_or("..");
            for _ in 0..6 {
                let _ = parts.next();
            }
            let path = parts.next().unwrap_or("").replace('\\', "/");
            if !path.is_empty() {
                push_porcelain_xy(xy, &path, &mut staged, &mut unstaged);
            }
        } else if line.starts_with("2 ") {
            let mut parts = line.splitn(10, ' ');
            let _rec = parts.next();
            let xy = parts.next().unwrap_or("..");
            for _ in 0..7 {
                let _ = parts.next();
            }
            let raw_paths = parts.next().unwrap_or("");
            let path = raw_paths
                .split('\t')
                .next()
                .unwrap_or("")
                .replace('\\', "/");
            if !path.is_empty() {
                push_porcelain_xy(xy, &path, &mut staged, &mut unstaged);
            }
        } else if line.starts_with("u ") {
            let mut parts = line.splitn(11, ' ');
            for _ in 0..10 {
                let _ = parts.next();
            }
            let path = parts.next().unwrap_or("").replace('\\', "/");
            if !path.is_empty() {
                unstaged.push(ChangedFile {
                    path,
                    status: FileStatus::Conflicted,
                });
            }
        } else if let Some(rest) = line.strip_prefix("? ") {
            let path = rest.trim().replace('\\', "/");
            if !path.is_empty() {
                unstaged.push(ChangedFile {
                    path,
                    status: FileStatus::Untracked,
                });
            }
        }
    }

    staged.sort_by(|a, b| a.path.cmp(&b.path));
    unstaged.sort_by(|a, b| a.path.cmp(&b.path));

    let branches = read_local_branches(repo_root);
    let recent_commits = read_recent_commits(repo_root, 15);
    let stashes = list_stashes(repo_root).unwrap_or_default();

    let summary = RepoSummary {
        name,
        root: repo_root.to_path_buf(),
        branch,
        ahead,
        behind,
        staged_count: staged.len(),
        unstaged_count: unstaged.len(),
    };

    Ok(RepoState {
        summary,
        staged,
        unstaged,
        branches,
        recent_commits,
        stashes,
    })
}

fn push_porcelain_xy(
    xy: &str,
    path: &str,
    staged: &mut Vec<ChangedFile>,
    unstaged: &mut Vec<ChangedFile>,
) {
    let mut chars = xy.chars();
    let x = chars.next().unwrap_or('.');
    let y = chars.next().unwrap_or('.');

    if let Some(status) = match x {
        'A' => Some(FileStatus::Added),
        'M' | 'T' => Some(FileStatus::Modified),
        'D' => Some(FileStatus::Deleted),
        'R' | 'C' => Some(FileStatus::Renamed),
        _ => None,
    } {
        staged.push(ChangedFile {
            path: path.to_string(),
            status,
        });
    }

    if let Some(status) = match y {
        'M' | 'T' => Some(FileStatus::Modified),
        'D' => Some(FileStatus::Deleted),
        'A' => Some(FileStatus::Added),
        'R' | 'C' => Some(FileStatus::Renamed),
        _ => None,
    } {
        unstaged.push(ChangedFile {
            path: path.to_string(),
            status,
        });
    }
}

fn read_local_branches(repo_root: &Path) -> Vec<BranchInfo> {
    let Ok(out) = run_git_readonly(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(HEAD)\t%(refname:short)",
            "refs/heads",
        ],
    ) else {
        return Vec::new();
    };

    let mut branches = Vec::new();
    for line in out.lines() {
        let Some((head_mark, name)) = line.split_once('\t') else {
            continue;
        };
        let bname = name.trim();
        if !bname.is_empty() {
            branches.push(BranchInfo {
                name: bname.to_string(),
                is_current: head_mark.trim() == "*",
            });
        }
    }
    branches.sort_by(|a, b| b.is_current.cmp(&a.is_current).then_with(|| a.name.cmp(&b.name)));
    branches
}

fn read_recent_commits(repo_root: &Path, limit: usize) -> Vec<CommitEntry> {
    let limit_arg = format!("-n{limit}");
    let Ok(out) = run_git_readonly(
        repo_root,
        &["log", &limit_arg, "--format=%h\t%s\t%an\t%ct\t%P"],
    ) else {
        return Vec::new();
    };

    let mut commits = Vec::new();
    for line in out.lines() {
        let mut parts = line.splitn(5, '\t');
        let Some(short_id) = parts.next() else {
            continue;
        };
        let summary = parts.next().unwrap_or("");
        let author = parts.next().unwrap_or("Unknown");
        let timestamp = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
        let parents = parts.next().unwrap_or("");
        let is_merge = parents.split_whitespace().count() > 1;
        if !short_id.trim().is_empty() {
            commits.push(CommitEntry {
                short_id: short_id.trim().to_string(),
                summary: summary.to_string(),
                author: author.to_string(),
                timestamp,
                is_merge,
            });
        }
    }
    commits
}

/// Produces a full unified patch for a historical commit (supports both normal and merge commits).
pub fn get_commit_diff(repo_root: &Path, commit_id: &str) -> Result<String> {
    run_git_readonly(
        repo_root,
        &[
            "show",
            "--format=",
            "--patch",
            "--no-color",
            "--unified=3",
            "-m",
            "--first-parent",
            commit_id,
        ],
    )
}

/// Produces a unified diff and parsed hunks for `rel_path`.
pub fn get_file_diff(
    repo_root: &Path,
    rel_path: &str,
    staged: bool,
    untracked: bool,
) -> Result<FileDiff> {
    let raw_patch = if untracked && !staged {
        build_untracked_diff(repo_root, rel_path)?
    } else {
        let mut args = vec!["diff", "--no-color", "--unified=3"];
        if staged {
            args.push("--cached");
        }
        args.push("--");
        args.push(rel_path);
        run_git_readonly(repo_root, &args)?
    };

    let hunks = parse_diff_hunks(&raw_patch);

    Ok(FileDiff {
        rel_path: rel_path.to_string(),
        staged,
        raw_patch,
        hunks,
    })
}

pub(crate) fn build_untracked_diff(repo_root: &Path, rel_path: &str) -> Result<String> {
    let full = repo_root.join(rel_path);
    let bytes = fs::read(&full)
        .with_context(|| format!("failed to read untracked file {}", full.display()))?;
    let probe = bytes.len().min(2048);
    if bytes[..probe].contains(&0) {
        return Ok(format!(
            "diff --git a/{rel_path} b/{rel_path}\nnew file mode 100644\nBinary files /dev/null and b/{rel_path} differ\n"
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let count = lines.len();
    let mut patch = format!(
        "diff --git a/{rel_path} b/{rel_path}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel_path}\n@@ -0,0 +1,{count} @@\n"
    );
    for line in lines {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    Ok(patch)
}

/// Parses unified diff hunks and builds standalone `apply_patch` payloads for hunk staging.
pub fn parse_diff_hunks(raw_patch: &str) -> Vec<DiffHunk> {
    let mut file_header_lines = Vec::new();
    let mut hunks = Vec::new();
    let mut in_hunks = false;

    let mut current_header = String::new();
    let mut current_ranges = (0u32, 0u32, 0u32, 0u32);
    let mut current_body = Vec::new();

    for line in raw_patch.lines() {
        if line.starts_with("@@ ") {
            if in_hunks {
                hunks.push(finalize_hunk(
                    hunks.len(),
                    &file_header_lines,
                    &current_header,
                    current_ranges,
                    &current_body,
                ));
                current_body.clear();
            }
            in_hunks = true;
            current_header = line.to_string();
            current_ranges = parse_hunk_header(line);
        } else if !in_hunks {
            file_header_lines.push(line.to_string());
        } else {
            current_body.push(line.to_string());
        }
    }

    if in_hunks {
        hunks.push(finalize_hunk(
            hunks.len(),
            &file_header_lines,
            &current_header,
            current_ranges,
            &current_body,
        ));
    }

    hunks
}

fn finalize_hunk(
    index: usize,
    file_header_lines: &[String],
    header: &str,
    ranges: (u32, u32, u32, u32),
    body: &[String],
) -> DiffHunk {
    let patch_body = body.join("\n");
    let mut apply_patch = String::new();
    for h in file_header_lines {
        apply_patch.push_str(h);
        apply_patch.push('\n');
    }
    apply_patch.push_str(header);
    apply_patch.push('\n');
    for b in body {
        apply_patch.push_str(b);
        apply_patch.push('\n');
    }

    DiffHunk {
        index,
        header: header.to_string(),
        old_start: ranges.0,
        old_lines: ranges.1,
        new_start: ranges.2,
        new_lines: ranges.3,
        patch: patch_body,
        apply_patch,
    }
}

fn parse_hunk_header(line: &str) -> (u32, u32, u32, u32) {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 3 {
        return (0, 0, 0, 0);
    }
    let (old_s, old_l) = parse_range_token(parts[1].trim_start_matches('-'));
    let (new_s, new_l) = parse_range_token(parts[2].trim_start_matches('+'));
    (old_s, old_l, new_s, new_l)
}

fn parse_range_token(token: &str) -> (u32, u32) {
    match token.split_once(',') {
        Some((s, l)) => (s.parse().unwrap_or(0), l.parse().unwrap_or(0)),
        None => (token.parse().unwrap_or(0), 1),
    }
}

/// Stages a single path (`git add -- <path>`).
pub fn stage_file(repo_root: &Path, rel_path: &str) -> Result<()> {
    run_git(repo_root, &["add", "--", rel_path])?;
    Ok(())
}

/// Unstages a single path (`git reset -q HEAD -- <path>`, falling back to `git rm --cached` on unborn HEAD).
pub fn unstage_file(repo_root: &Path, rel_path: &str) -> Result<()> {
    if run_git(repo_root, &["reset", "-q", "HEAD", "--", rel_path]).is_err() {
        run_git(repo_root, &["rm", "--cached", "-f", "--", rel_path])?;
    }
    Ok(())
}

/// Stages all working-tree changes (`git add -A`).
pub fn stage_all(repo_root: &Path) -> Result<()> {
    run_git(repo_root, &["add", "-A"])?;
    Ok(())
}

/// Returns `true` if `rel_path` looks like a secret `.env` file (excluding templates like
/// `.env.example`, `.env.sample`, `.env.template`, `.env.dist`).
pub fn is_sensitive_env_path(rel_path: &str) -> bool {
    let file_name = Path::new(rel_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let lower = file_name.to_ascii_lowercase();
    if lower == ".env" {
        return true;
    }
    if let Some(suffix) = lower.strip_prefix(".env.") {
        return !matches!(
            suffix,
            "example" | "sample" | "template" | "dist" | "defaults"
        );
    }
    false
}

/// Stages working-tree changes for automated agent commits while excluding untracked
/// sensitive `.env*` files (which worktree setup may have copied for local execution).
pub fn stage_all_safe_for_agent(repo_root: &Path) -> Result<()> {
    // Capture untracked sensitive `.env*` files BEFORE staging so we never accidentally
    // commit copied secrets when a repo does not list `.env*` in `.gitignore`.
    let status_out = run_git(repo_root, &["status", "--porcelain", "-uall"])?;
    let mut untracked_env_files: Vec<String> = Vec::new();
    for line in status_out.lines() {
        if let Some(raw_path) = line.strip_prefix("?? ") {
            let trimmed = raw_path.trim().trim_matches('"');
            if !trimmed.is_empty() && is_sensitive_env_path(trimmed) {
                untracked_env_files.push(trimmed.to_string());
            }
        }
    }

    run_git(repo_root, &["add", "-A"])?;

    for env_path in untracked_env_files {
        let _ = unstage_file(repo_root, &env_path);
    }
    Ok(())
}

/// Returns `true` when there is at least one staged change in the index ready to commit.
pub fn has_staged_changes(repo_root: &Path) -> Result<bool> {
    let out = run_git(repo_root, &["diff", "--cached", "--name-only"])?;
    Ok(!out.trim().is_empty())
}

/// Unstages all staged changes (`git reset -q HEAD`).
pub fn unstage_all(repo_root: &Path) -> Result<()> {
    if run_git(repo_root, &["reset", "-q", "HEAD"]).is_err() {
        run_git(repo_root, &["rm", "--cached", "-rf", "."])?;
    }
    Ok(())
}

/// Discards working-tree changes for one file (or deletes an untracked file).
pub fn discard_file(repo_root: &Path, rel_path: &str, is_untracked: bool) -> Result<()> {
    let rel = Path::new(rel_path);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("refusing to discard path outside repository: '{rel_path}'");
    }
    if is_untracked {
        let target = repo_root.join(rel);
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return Ok(());
        };
        if meta.file_type().is_symlink() {
            let _ = fs::remove_file(&target).or_else(|_| fs::remove_dir(&target));
        } else if meta.is_dir() {
            fs::remove_dir_all(&target)?;
        } else {
            fs::remove_file(&target)?;
        }
        return Ok(());
    }
    run_git(repo_root, &["checkout", "--", rel_path])?;
    Ok(())
}

/// Applies a single hunk patch to the Git index (`git apply --cached --unidiff-zero`).
pub fn stage_hunk(repo_root: &Path, hunk_apply_patch: &str) -> Result<()> {
    run_git_with_stdin(
        repo_root,
        &["apply", "--cached", "--unidiff-zero", "-"],
        hunk_apply_patch,
    )?;
    Ok(())
}

/// Reverts a single staged hunk patch from the Git index (`git apply --cached -R --unidiff-zero`).
pub fn unstage_hunk(repo_root: &Path, hunk_apply_patch: &str) -> Result<()> {
    run_git_with_stdin(
        repo_root,
        &["apply", "--cached", "-R", "--unidiff-zero", "-"],
        hunk_apply_patch,
    )?;
    Ok(())
}

/// Reverts a single unstaged working-tree hunk directly on disk (`git apply -R --unidiff-zero`).
pub fn revert_hunk(repo_root: &Path, hunk_apply_patch: &str) -> Result<()> {
    run_git_with_stdin(
        repo_root,
        &["apply", "-R", "--unidiff-zero", "-"],
        hunk_apply_patch,
    )?;
    Ok(())
}

/// Commits currently staged changes using `message` and returns the resulting short commit SHA.
pub fn commit(repo_root: &Path, message: &str) -> Result<String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        bail!("commit message cannot be empty");
    }
    run_git_with_stdin(repo_root, &["commit", "-F", "-"], trimmed)?;
    let sha = run_git(repo_root, &["rev-parse", "--short", "HEAD"])?;
    Ok(sha.trim().to_string())
}

/// Amends the latest commit (`git commit --amend -F -`) with `message` and staged changes.
pub fn commit_amend(repo_root: &Path, message: &str) -> Result<String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        bail!("commit message cannot be empty");
    }
    run_git_with_stdin(repo_root, &["commit", "--amend", "-F", "-"], trimmed)?;
    let sha = run_git(repo_root, &["rev-parse", "--short", "HEAD"])?;
    Ok(sha.trim().to_string())
}

/// Lists stash entries in `repo_root`.
pub fn list_stashes(repo_root: &Path) -> Result<Vec<StashEntry>> {
    let out = match run_git_readonly(repo_root, &["stash", "list", "--format=%gd\t%s"]) {
        Ok(o) => o,
        Err(_) => return Ok(Vec::new()),
    };
    let mut entries = Vec::new();
    for (index, line) in out.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (reference, message) = match trimmed.split_once('\t') {
            Some((r, m)) => (r.trim().to_string(), m.trim().to_string()),
            None => (format!("stash@{{{index}}}"), trimmed.to_string()),
        };
        entries.push(StashEntry {
            index,
            reference,
            message,
        });
    }
    Ok(entries)
}

/// Pushes current working tree changes onto the Git stash.
pub fn stash_push(repo_root: &Path, message: &str, include_untracked: bool) -> Result<()> {
    let mut args = vec!["stash", "push"];
    if include_untracked {
        args.push("-u");
    }
    let trimmed = message.trim();
    if !trimmed.is_empty() {
        args.push("-m");
        args.push(trimmed);
    }
    run_git(repo_root, &args)?;
    Ok(())
}

/// Pops stash entry `index` (`git stash pop stash@{index}`).
pub fn stash_pop(repo_root: &Path, index: usize) -> Result<()> {
    let reference = format!("stash@{{{index}}}");
    run_git(repo_root, &["stash", "pop", &reference])?;
    Ok(())
}

/// Applies stash entry `index` without dropping it.
pub fn stash_apply(repo_root: &Path, index: usize) -> Result<()> {
    let reference = format!("stash@{{{index}}}");
    run_git(repo_root, &["stash", "apply", &reference])?;
    Ok(())
}

/// Drops stash entry `index`.
pub fn stash_drop(repo_root: &Path, index: usize) -> Result<()> {
    let reference = format!("stash@{{{index}}}");
    run_git(repo_root, &["stash", "drop", &reference])?;
    Ok(())
}

/// Resolves a conflicted path by accepting either `--ours` or `--theirs` and staging it.
pub fn resolve_conflict(repo_root: &Path, rel_path: &str, use_ours: bool) -> Result<()> {
    let flag = if use_ours { "--ours" } else { "--theirs" };
    run_git(repo_root, &["checkout", flag, "--", rel_path])?;
    run_git(repo_root, &["add", "--", rel_path])?;
    Ok(())
}

/// Parses `-U0` unified diff output into zero-based editor gutter line ranges.
pub fn parse_gutter_changes(raw_u0_diff: &str) -> Vec<GutterLineRange> {
    let mut out = Vec::new();
    for line in raw_u0_diff.lines() {
        if !line.starts_with("@@ ") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let (_, old_count) = parse_range_token(parts[1].trim_start_matches('-'));
        let (new_start_1, new_count) = parse_range_token(parts[2].trim_start_matches('+'));

        if old_count == 0 && new_count > 0 {
            let start = new_start_1.saturating_sub(1);
            out.push(GutterLineRange {
                start_line: start,
                end_line: start + new_count,
                kind: GutterLineKind::Added,
            });
        } else if new_count == 0 && old_count > 0 {
            let anchor = new_start_1;
            out.push(GutterLineRange {
                start_line: anchor,
                end_line: anchor,
                kind: GutterLineKind::Deleted,
            });
        } else if old_count > 0 && new_count > 0 {
            let start = new_start_1.saturating_sub(1);
            let mod_count = old_count.min(new_count);
            out.push(GutterLineRange {
                start_line: start,
                end_line: start + mod_count,
                kind: GutterLineKind::Modified,
            });
            if new_count > old_count {
                out.push(GutterLineRange {
                    start_line: start + mod_count,
                    end_line: start + new_count,
                    kind: GutterLineKind::Added,
                });
            }
        }
    }
    out
}

/// Computes working-tree gutter line markers against `HEAD` (or index) for `rel_path`.
pub fn get_file_gutter_changes(repo_root: &Path, rel_path: &str) -> Result<Vec<GutterLineRange>> {
    let raw = match run_git_readonly(repo_root, &["diff", "--no-color", "-U0", "HEAD", "--", rel_path]) {
        Ok(out) => out,
        Err(_) => run_git_readonly(repo_root, &["diff", "--no-color", "-U0", "--", rel_path])
            .unwrap_or_default(),
    };
    Ok(parse_gutter_changes(&raw))
}

/// Queries `git blame` for a single 1-based line inside `rel_path`.
pub fn blame_line(
    repo_root: &Path,
    rel_path: &str,
    line_1based: usize,
) -> Result<Option<BlameInfo>> {
    let line_spec = format!("{line_1based},{line_1based}");
    let out = match run_git_readonly(
        repo_root,
        &["blame", "-L", &line_spec, "--porcelain", "--", rel_path],
    ) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };

    let mut lines = out.lines();
    let Some(header) = lines.next() else {
        return Ok(None);
    };
    let full_sha = header.split_whitespace().next().unwrap_or("");
    if full_sha.is_empty() || full_sha.chars().all(|c| c == '0') {
        return Ok(Some(BlameInfo {
            short_sha: "uncommitted".to_string(),
            author: "You".to_string(),
            timestamp: 0,
            summary: "Not committed yet".to_string(),
        }));
    }

    let short_sha: String = full_sha.chars().take(7).collect();
    let mut author = String::new();
    let mut timestamp = 0i64;
    let mut summary = String::new();

    for l in lines {
        if let Some(rest) = l.strip_prefix("author ") {
            author = rest.trim().to_string();
        } else if let Some(rest) = l.strip_prefix("author-time ") {
            timestamp = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = l.strip_prefix("summary ") {
            summary = rest.trim().to_string();
        }
    }

    Ok(Some(BlameInfo {
        short_sha,
        author,
        timestamp,
        summary,
    }))
}

/// Checks out an existing local branch.
pub fn checkout_branch(repo_root: &Path, branch: &str) -> Result<()> {
    run_git(repo_root, &["checkout", branch])?;
    Ok(())
}

/// Creates and switches to a new local branch.
pub fn create_branch(repo_root: &Path, name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("branch name cannot be empty");
    }
    run_git(repo_root, &["checkout", "-b", trimmed])?;
    Ok(())
}

/// Pushes current branch to remote via Git CLI (preserving SSH / Windows Credential Manager).
pub fn push(repo_root: &Path) -> Result<String> {
    run_git(repo_root, &["push"])
}

/// Publishes a local branch to `origin` and sets it as the upstream tracking branch.
pub fn push_set_upstream(repo_root: &Path, branch: &str) -> Result<String> {
    let trimmed = branch.trim();
    if trimmed.is_empty() || trimmed == "HEAD" {
        bail!("cannot publish detached HEAD; checkout a named branch first");
    }
    run_git(repo_root, &["push", "-u", "origin", trimmed])
}

/// Pulls from upstream via Git CLI.
pub fn pull(repo_root: &Path) -> Result<String> {
    run_git(repo_root, &["pull"])
}

/// Pulls from upstream with rebase (`git pull --rebase`) for clean linear history.
pub fn pull_rebase(repo_root: &Path) -> Result<String> {
    run_git(repo_root, &["pull", "--rebase"])
}

/// Syncs current branch like VS Code / Cursor ("Sync Changes"): pulls incoming commits
/// (rebase by default), then pushes outgoing commits.
pub fn sync_branch(repo_root: &Path, rebase: bool) -> Result<String> {
    if rebase {
        pull_rebase(repo_root)?;
    } else {
        pull(repo_root)?;
    }
    push(repo_root)
}

/// Stashes uncommitted changes (including untracked files), pulls incoming commits
/// (optionally pushing afterwards), and restores the stash automatically.
pub fn stash_pull_and_pop(repo_root: &Path, rebase: bool, then_push: bool) -> Result<String> {
    let before = list_stashes(repo_root).unwrap_or_default().len();
    let _ = stash_push(repo_root, "Tylos auto-stash before sync", true);
    let after = list_stashes(repo_root).unwrap_or_default().len();
    let stashed = after > before;

    let sync_res = if then_push {
        sync_branch(repo_root, rebase)
    } else if rebase {
        pull_rebase(repo_root)
    } else {
        pull(repo_root)
    };

    if stashed {
        if let Err(pop_err) = stash_pop(repo_root, 0) {
            if sync_res.is_ok() {
                return Err(anyhow::anyhow!(
                    "Synced remote changes, but restoring stashed changes hit a conflict: {pop_err}"
                ));
            }
        }
    }
    sync_res
}

/// Fetches from all remotes via Git CLI.
pub fn fetch(repo_root: &Path) -> Result<String> {
    run_git(repo_root, &["fetch", "--all", "--prune"])
}

/// Categorized Git sync/push/pull error used by the IDE to render human-friendly
/// inline guidance and 1-click recovery actions (VS Code / GitHub Desktop style).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitActionErrorKind {
    /// Remote branch has newer commits (`[rejected] ... (fetch first)` / `non-fast-forward`).
    RemoteAhead,
    /// Local branch has no upstream tracking branch yet (`--set-upstream`).
    NoUpstream,
    /// Uncommitted local edits block pull/rebase/checkout.
    UncommittedChanges,
    /// Pull/rebase/merge produced merge conflicts.
    MergeConflict,
    /// Authentication / credentials / token rejected by remote.
    AuthFailed,
    /// Remote host unreachable, DNS error, or network timeout.
    NetworkError,
    /// Unclassified Git CLI failure.
    Other,
}

/// Structured, human-friendly summary of a Git operation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFriendlyError {
    pub kind: GitActionErrorKind,
    pub action: String,
    pub branch: String,
    pub title: String,
    pub description: String,
    pub raw_details: String,
}

/// Translates noisy raw `git` stderr into a concise, actionable [`GitFriendlyError`].
pub fn classify_git_error(action: &str, branch: &str, raw_error: &str) -> GitFriendlyError {
    let lower = raw_error.to_ascii_lowercase();
    let br = if branch.trim().is_empty() {
        "current branch"
    } else {
        branch.trim()
    };

    // Strip redundant `git [...] failed:` wrapper prefix + harmless redirect warnings for clean display.
    let trimmed_raw = raw_error.trim();
    let stripped_raw = if trimmed_raw.starts_with("git [") {
        if let Some((_, rest)) = trimmed_raw.split_once("] failed:") {
            rest.trim()
        } else {
            trimmed_raw
        }
    } else {
        trimmed_raw
    };
    let cleaned_lines: Vec<&str> = stripped_raw
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.to_ascii_lowercase().starts_with("warning: redirecting to ")
                && !l.starts_with("hint: See the 'Note about fast-forwards'")
        })
        .collect();
    let raw_details = if cleaned_lines.is_empty() {
        stripped_raw.to_string()
    } else {
        cleaned_lines.join("\n")
    };

    let (kind, title, description) = if lower.contains("has no upstream branch")
        || lower.contains("no tracking information for the current branch")
        || lower.contains("--set-upstream")
    {
        (
            GitActionErrorKind::NoUpstream,
            format!("Branch '{br}' is not published yet"),
            "Publish this branch to origin so you can push and pull commits.".to_string(),
        )
    } else if lower.contains("conflict")
        || lower.contains("automatic merge failed")
        || lower.contains("fix conflicts")
        || lower.contains("could not apply")
    {
        (
            GitActionErrorKind::MergeConflict,
            "Merge conflict detected".to_string(),
            "Resolve the conflicted files in Source Control below, then continue or commit."
                .to_string(),
        )
    } else if lower.contains("would be overwritten by")
        || lower.contains("you have unstaged changes")
        || lower.contains("cannot pull with rebase")
        || lower.contains("please commit or stash")
        || lower.contains("local changes to the following files")
    {
        (
            GitActionErrorKind::UncommittedChanges,
            format!("Uncommitted changes block {action}"),
            "Auto-stash your local edits, pull remote updates, and restore them cleanly."
                .to_string(),
        )
    } else if lower.contains("fetch first")
        || lower.contains("non-fast-forward")
        || lower.contains("updates were rejected because the remote contains work")
        || lower.contains("tip of your current branch is behind")
        || (lower.contains("[rejected]") && lower.contains("push"))
    {
        (
            GitActionErrorKind::RemoteAhead,
            format!("Remote '{br}' has newer commits"),
            "Pull remote changes first before pushing so no commits on the server are overwritten."
                .to_string(),
        )
    } else if lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("permission denied (publickey)")
        || lower.contains("terminal prompts disabled")
        || lower.contains("returned error: 401")
        || lower.contains("returned error: 403")
        || lower.contains("access denied")
    {
        (
            GitActionErrorKind::AuthFailed,
            "Git authentication failed".to_string(),
            "Verify your Git credentials, SSH key, or Personal Access Token for this remote."
                .to_string(),
        )
    } else if lower.contains("could not resolve host")
        || lower.contains("unable to access")
        || lower.contains("failed to connect")
        || lower.contains("timed out")
        || lower.contains("connection reset")
    {
        (
            GitActionErrorKind::NetworkError,
            "Cannot reach remote Git server".to_string(),
            "Check your network or VPN connection, then retry.".to_string(),
        )
    } else {
        let first_meaningful = cleaned_lines
            .iter()
            .copied()
            .find(|l| !l.starts_with("hint:"))
            .unwrap_or("Git command exited with an error.");
        let trimmed_first = first_meaningful
            .split_once("failed:")
            .map(|(_, rest)| rest.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(first_meaningful);
        (
            GitActionErrorKind::Other,
            format!("Git {action} failed"),
            trimmed_first.chars().take(180).collect(),
        )
    };

    GitFriendlyError {
        kind,
        action: action.to_string(),
        branch: br.to_string(),
        title,
        description,
        raw_details,
    }
}

/// Collects diff text for AI commit generation, preferring staged changes when present.
pub fn collect_diff_for_ai(repo_root: &Path) -> Result<AiDiffSource> {
    let state = inspect_repo(repo_root)?;
    let untracked_files: Vec<String> = state
        .unstaged
        .iter()
        .filter(|f| f.status == FileStatus::Untracked)
        .map(|f| f.path.clone())
        .collect();

    if !state.staged.is_empty() {
        let raw_diff = run_git_readonly(repo_root, &["diff", "--cached", "--no-color"])?;
        return Ok(AiDiffSource {
            from_staged: true,
            raw_diff,
            untracked_files: Vec::new(),
        });
    }

    let mut raw_diff = run_git_readonly(repo_root, &["diff", "--no-color"])?;
    for path in untracked_files.iter().take(5) {
        if let Ok(extra) = build_untracked_diff(repo_root, path) {
            raw_diff.push_str(&extra);
        }
    }

    Ok(AiDiffSource {
        from_staged: false,
        raw_diff,
        untracked_files,
    })
}

/// Visual commit-graph row parsed from `git log --all --graph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphCommit {
    pub graph_prefix: String,
    pub hash: String,
    pub short_hash: String,
    pub parents: Vec<String>,
    pub refs: Vec<String>,
    pub author: String,
    pub timestamp: i64,
    pub subject: String,
}

/// Lists commits across all branches with ASCII lane topology for the visual Git Graph.
pub fn list_commit_graph(repo_root: &Path, limit: usize) -> Result<Vec<GraphCommit>> {
    let max_n = limit.clamp(1, 250).to_string();
    let format = "%x1f%H%x1f%h%x1f%P%x1f%D%x1f%an%x1f%ct%x1f%s";
    let raw = run_git_readonly(
        repo_root,
        &[
            "log",
            "--all",
            "--graph",
            "--date-order",
            "-n",
            &max_n,
            &format!("--format={format}"),
        ],
    )?;

    let mut out = Vec::new();
    for line in raw.lines() {
        let Some((prefix, rest)) = line.split_once('\x1f') else {
            continue;
        };
        let parts: Vec<&str> = rest.split('\x1f').collect();
        if parts.len() < 7 {
            continue;
        }
        let parents = parts[2]
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let refs = parts[3]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        out.push(GraphCommit {
            graph_prefix: prefix.to_string(),
            hash: parts[0].trim().to_string(),
            short_hash: parts[1].trim().to_string(),
            parents,
            refs,
            author: parts[4].trim().to_string(),
            timestamp: parts[5].trim().parse().unwrap_or(0),
            subject: parts[6].trim().to_string(),
        });
    }
    Ok(out)
}

/// Applies `git cherry-pick <commit>` on `repo_root`.
pub fn cherry_pick_commit(repo_root: &Path, commit_hash: &str) -> Result<String> {
    let trimmed = commit_hash.trim();
    if trimmed.is_empty() {
        bail!("commit hash cannot be empty");
    }
    run_git(repo_root, &["cherry-pick", trimmed])
}

/// Applies `git revert --no-edit <commit>` on `repo_root`.
pub fn revert_commit(repo_root: &Path, commit_hash: &str) -> Result<String> {
    let trimmed = commit_hash.trim();
    if trimmed.is_empty() {
        bail!("commit hash cannot be empty");
    }
    run_git(repo_root, &["revert", "--no-edit", trimmed])
}

/// Classification of an unmerged Git conflict entry (Orca-style 7 conflict states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictKind {
    BothModified,
    BothAdded,
    BothDeleted,
    AddedByUs,
    AddedByThem,
    DeletedByUs,
    DeletedByThem,
}

impl ConflictKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::BothModified => "Both modified",
            Self::BothAdded => "Both added",
            Self::BothDeleted => "Both deleted",
            Self::AddedByUs => "Added by us",
            Self::AddedByThem => "Added by them",
            Self::DeletedByUs => "Deleted by us",
            Self::DeletedByThem => "Deleted by them",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::BothModified => "Resolve the conflict markers or pick Ours/Theirs",
            Self::BothAdded => "Choose which added version to keep, or combine them",
            Self::BothDeleted => "Stage deletion or restore one side",
            Self::AddedByUs => "Review whether to keep our added file",
            Self::AddedByThem => "Review whether to keep their added file",
            Self::DeletedByUs => "Keep deletion (Ours) or restore their file (Theirs)",
            Self::DeletedByThem => "Keep our file (Ours) or accept deletion (Theirs)",
        }
    }
}

/// Detailed merge/rebase conflict entry for the Git panel & editor banner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictEntry {
    pub path: String,
    pub kind: ConflictKind,
    pub hint: String,
}

/// Classifies all currently unmerged conflict entries in `repo_root`.
pub fn inspect_merge_conflicts(repo_root: &Path) -> Result<Vec<ConflictEntry>> {
    let raw = run_git_readonly(repo_root, &["status", "--porcelain=v1", "-uall"])?;
    let mut out = Vec::new();
    for line in raw.lines() {
        if line.len() < 4 {
            continue;
        }
        let xy = &line[..2];
        let kind = match xy {
            "UU" => ConflictKind::BothModified,
            "AA" => ConflictKind::BothAdded,
            "DD" => ConflictKind::BothDeleted,
            "AU" => ConflictKind::AddedByUs,
            "UA" => ConflictKind::AddedByThem,
            "DU" => ConflictKind::DeletedByUs,
            "UD" => ConflictKind::DeletedByThem,
            _ => continue,
        };
        let path = line[3..].trim().trim_matches('"').to_string();
        if !path.is_empty() {
            out.push(ConflictEntry {
                path,
                kind,
                hint: kind.hint().to_string(),
            });
        }
    }
    Ok(out)
}

/// Resolves a conflicted file using `--ours` or `--theirs` and stages it.
pub fn resolve_conflict_side(repo_root: &Path, rel_path: &str, use_ours: bool) -> Result<()> {
    let side = if use_ours { "--ours" } else { "--theirs" };
    run_git(repo_root, &["checkout", side, "--", rel_path])?;
    run_git(repo_root, &["add", "--", rel_path])?;
    Ok(())
}

/// Detects an in-progress merge, rebase, cherry-pick, or revert in `repo_root`.
pub fn detect_in_progress_git_op(repo_root: &Path) -> Option<&'static str> {
    let git_dir_raw = run_git_readonly(repo_root, &["rev-parse", "--git-dir"]).ok()?;
    let git_dir_trimmed = git_dir_raw.trim();
    if git_dir_trimmed.is_empty() {
        return None;
    }
    let git_dir = {
        let p = PathBuf::from(git_dir_trimmed);
        if p.is_absolute() {
            p
        } else {
            repo_root.join(p)
        }
    };
    if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        Some("rebase")
    } else if git_dir.join("MERGE_HEAD").exists() {
        Some("merge")
    } else if git_dir.join("CHERRY_PICK_HEAD").exists() {
        Some("cherry-pick")
    } else if git_dir.join("REVERT_HEAD").exists() {
        Some("revert")
    } else {
        None
    }
}

/// Aborts whichever Git operation (`merge`, `rebase`, `cherry-pick`, or `revert`) is currently in progress.
pub fn abort_git_operation(repo_root: &Path) -> Result<&'static str> {
    let Some(op) = detect_in_progress_git_op(repo_root) else {
        bail!("No merge, rebase, cherry-pick, or revert is currently in progress");
    };
    run_git(repo_root, &[op, "--abort"])?;
    Ok(op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};
    use tylos_workspace::WorkspaceManifest;

    fn init_temp_repo(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_git_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init"]).unwrap();
        run_git(&dir, &["config", "user.name", "Tylos Tester"]).unwrap();
        run_git(&dir, &["config", "user.email", "tester@tylos.dev"]).unwrap();

        let lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        fs::write(dir.join("app.rs"), lines.join("\n") + "\n").unwrap();
        stage_all(&dir).unwrap();
        commit(&dir, "chore: initial commit").unwrap();
        dir
    }

    #[test]
    fn repo_summary_clean_state() {
        let summary = RepoSummary {
            name: "tylos".to_string(),
            root: PathBuf::from("."),
            branch: "main".to_string(),
            ahead: 0,
            behind: 0,
            staged_count: 0,
            unstaged_count: 0,
        };
        assert_eq!(summary.staged_count + summary.unstaged_count, 0);
    }

    #[test]
    fn stages_hunks_commits_and_switches_branches() {
        let dir = init_temp_repo("workflow");

        let mut lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        lines[1] = "line 2 edited".to_string();
        lines[27] = "line 28 edited".to_string();
        fs::write(dir.join("app.rs"), lines.join("\n") + "\n").unwrap();

        let state = inspect_repo(&dir).unwrap();
        assert_eq!(state.unstaged.len(), 1);
        assert!(state.staged.is_empty());

        let diff = get_file_diff(&dir, "app.rs", false, false).unwrap();
        assert_eq!(diff.hunks.len(), 2);

        stage_hunk(&dir, &diff.hunks[0].apply_patch).unwrap();
        let after_hunk_stage = inspect_repo(&dir).unwrap();
        assert_eq!(after_hunk_stage.staged.len(), 1);
        assert_eq!(after_hunk_stage.unstaged.len(), 1);

        let staged_diff = get_file_diff(&dir, "app.rs", true, false).unwrap();
        assert_eq!(staged_diff.hunks.len(), 1);
        unstage_hunk(&dir, &staged_diff.hunks[0].apply_patch).unwrap();
        let after_unstage = inspect_repo(&dir).unwrap();
        assert!(after_unstage.staged.is_empty());

        stage_file(&dir, "app.rs").unwrap();
        let ai_diff = collect_diff_for_ai(&dir).unwrap();
        assert!(ai_diff.from_staged);
        assert!(ai_diff.raw_diff.contains("line 2 edited"));

        let sha = commit(&dir, "feat: edit lines 2 and 28").unwrap();
        assert!(!sha.is_empty());
        assert!(get_commit_diff(&dir, &sha).unwrap().contains("line 2 edited"));

        let before_branch = inspect_repo(&dir).unwrap().summary.branch;
        create_branch(&dir, "feat/tylos-test").unwrap();
        assert_eq!(
            inspect_repo(&dir).unwrap().summary.branch,
            "feat/tylos-test"
        );
        checkout_branch(&dir, &before_branch).unwrap();
        assert_eq!(inspect_repo(&dir).unwrap().summary.branch, before_branch);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn smoke_inspects_real_portal_workspace_repos_if_present() {
        let ws_path = Path::new(r"D:\VAA\Source\portal-workspace.code-workspace");
        if !ws_path.exists() {
            return;
        }
        let manifest = WorkspaceManifest::load(ws_path).unwrap();
        let roots = discover_repos(&manifest.roots);
        assert_eq!(roots.len(), 11);

        let started = Instant::now();
        let states = inspect_repos_parallel(&roots);
        let elapsed = started.elapsed();

        assert_eq!(states.len(), 11);
        let fe = states
            .iter()
            .find(|s| s.summary.name == "vaa-portal-fe")
            .expect("vaa-portal-fe repo should be present");
        assert_ne!(fe.summary.branch, "error");
        assert!(!fe.summary.branch.is_empty());

        println!("Inspected {} repos in {:?}:", states.len(), elapsed);
        for s in &states {
            println!(
                "  - {} [{}] +{} staged / {} unstaged",
                s.summary.name,
                s.summary.branch,
                s.summary.staged_count,
                s.summary.unstaged_count
            );
        }
    }

    #[test]
    fn parses_gutter_changes_and_supports_stash_amend_blame() {
        let parsed = parse_gutter_changes(
            "@@ -0,0 +1,2 @@\n@@ -5,2 +7,3 @@\n@@ -12,1 +14,0 @@\n",
        );
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].kind, GutterLineKind::Added);
        assert_eq!((parsed[0].start_line, parsed[0].end_line), (0, 2));
        assert_eq!(parsed[1].kind, GutterLineKind::Modified);
        assert_eq!((parsed[1].start_line, parsed[1].end_line), (6, 8));
        assert_eq!(parsed[2].kind, GutterLineKind::Added);
        assert_eq!((parsed[2].start_line, parsed[2].end_line), (8, 9));
        assert_eq!(parsed[3].kind, GutterLineKind::Deleted);
        assert_eq!((parsed[3].start_line, parsed[3].end_line), (14, 14));

        let dir = init_temp_repo("extras");
        let blame = blame_line(&dir, "app.rs", 1).unwrap().unwrap();
        assert_eq!(blame.author, "Tylos Tester");
        assert_eq!(blame.summary, "chore: initial commit");

        fs::write(dir.join("app.rs"), "modified line 1\n").unwrap();
        let gutter = get_file_gutter_changes(&dir, "app.rs").unwrap();
        assert!(!gutter.is_empty());

        stash_push(&dir, "wip edit", false).unwrap();
        let stashes = list_stashes(&dir).unwrap();
        assert_eq!(stashes.len(), 1);
        assert!(stashes[0].message.contains("wip edit"));

        stash_pop(&dir, 0).unwrap();
        assert!(list_stashes(&dir).unwrap().is_empty());

        stage_all(&dir).unwrap();
        let amended_sha = commit_amend(&dir, "chore: amended initial commit").unwrap();
        assert!(!amended_sha.is_empty());
        let st = inspect_repo(&dir).unwrap();
        assert_eq!(st.recent_commits[0].summary, "chore: amended initial commit");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stage_all_safe_for_agent_excludes_untracked_env_secrets_and_discard_blocks_traversal() {
        let dir = init_temp_repo("safe_stage");
        fs::write(dir.join(".env"), "API_KEY=super-secret\n").unwrap();
        fs::write(dir.join(".env.local"), "SECRET=123\n").unwrap();
        fs::write(dir.join(".env.example"), "API_KEY=changeme\n").unwrap();
        fs::write(dir.join("feature.rs"), "pub fn ok() {}\n").unwrap();

        stage_all_safe_for_agent(&dir).unwrap();
        assert!(has_staged_changes(&dir).unwrap());

        let staged_names = run_git(&dir, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(staged_names.contains("feature.rs"));
        assert!(staged_names.contains(".env.example"));
        assert!(
            !staged_names.lines().any(|l| l == ".env" || l == ".env.local"),
            "sensitive .env files must not be auto-staged: {staged_names}"
        );

        assert!(discard_file(&dir, "../outside.txt", true).is_err());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lists_commit_graph_and_classifies_conflicts() {
        let dir = init_temp_repo("graph_conflict");
        fs::write(dir.join("b.txt"), "hello\n").unwrap();
        stage_all(&dir).unwrap();
        commit(&dir, "feat: add b").unwrap();

        let graph = list_commit_graph(&dir, 10).unwrap();
        assert!(graph.len() >= 2);
        assert_eq!(graph[0].subject, "feat: add b");
        assert!(graph[0].graph_prefix.contains('*'));
        assert!(detect_in_progress_git_op(&dir).is_none());
        assert!(inspect_merge_conflicts(&dir).unwrap().is_empty());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn classifies_common_git_errors_into_friendly_recovery_states() {
        let rejected = "git [\"push\"] failed: warning: redirecting to https://gitlab.example/repo.git/\nTo https://gitlab.example/repo\n ! [rejected]        dev -> dev (fetch first)\nerror: failed to push some refs\nhint: Updates were rejected because the remote contains work that you do not have locally.";
        let e1 = classify_git_error("push", "dev", rejected);
        assert_eq!(e1.kind, GitActionErrorKind::RemoteAhead);
        assert!(e1.title.contains("dev"));
        assert!(!e1.raw_details.contains("warning: redirecting to"));

        let no_up = "fatal: The current branch feat/ci has no upstream branch.\nTo push the current branch and set the remote as upstream, use git push --set-upstream origin feat/ci";
        let e2 = classify_git_error("push", "feat/ci", no_up);
        assert_eq!(e2.kind, GitActionErrorKind::NoUpstream);

        let dirty = "error: cannot pull with rebase: You have unstaged changes.\nerror: please commit or stash them.";
        let e3 = classify_git_error("pull", "main", dirty);
        assert_eq!(e3.kind, GitActionErrorKind::UncommittedChanges);

        let auth = "remote: HTTP Basic: Access denied\nfatal: Authentication failed for 'https://gitlab.example/repo.git/'";
        let e4 = classify_git_error("fetch", "main", auth);
        assert_eq!(e4.kind, GitActionErrorKind::AuthFailed);

        let conflict = "Auto-merging src/app.rs\nCONFLICT (content): Merge conflict in src/app.rs\nAutomatic merge failed; fix conflicts and then commit the result.";
        let e5 = classify_git_error("pull", "dev", conflict);
        assert_eq!(e5.kind, GitActionErrorKind::MergeConflict);
    }
}
