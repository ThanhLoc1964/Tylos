//! Git worktree lifecycle management, safe Windows NTFS junction hooks,
//! merge-base diffing, and Merge/Squash/Rebase orchestration for Tylos.

use crate::{
    ChangedFile, FileStatus, build_untracked_diff, commit as git_commit, git_cmd_with_locks,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tylos_workspace::{HookEventKind, ProjectConfig, dunce_canonicalize, run_lifecycle_hooks};

#[cfg(windows)]
use crate::CREATE_NO_WINDOW;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Metadata for a Git worktree returned by `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub head_sha: String,
    pub branch: Option<String>,
    pub is_main: bool,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_locked: bool,
    pub is_prunable: bool,
}

/// Strategy used when integrating a worktree branch back into a target branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStrategy {
    Merge,
    Squash,
    Rebase,
}

/// Setup options applied immediately after creating a new worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorktreeSetupOptions {
    /// Copies `.env`, `.env.local`, `.env.*` regular files (never directories) from `repo_root`.
    pub copy_env_files: bool,
    /// Creates Windows NTFS junctions (`cmd /C mklink /J` + `CREATE_NO_WINDOW`) or Unix symlinks
    /// for configured heavy dirs if present in `repo_root` and absent in the worktree.
    /// Never deep-copies `node_modules` or `target`.
    pub junction_heavy_dirs: bool,
    /// Directory names to link when `junction_heavy_dirs` is enabled (defaults to `["node_modules", ".venv"]`).
    pub heavy_dir_names: Vec<String>,
    /// Optional shell command executed inside the new worktree directory after setup.
    pub custom_hook_cmd: Option<String>,
}

/// Lightweight status snapshot for background worktrees (without attaching LSP or watchers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeStatusSummary {
    pub path: PathBuf,
    pub branch: String,
    pub dirty_files: usize,
    pub additions: usize,
    pub deletions: usize,
    pub ahead: usize,
    pub behind: usize,
}

/// Aggregated diff between a worktree (committed + staged + unstaged + untracked) and a base ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiffSummary {
    pub base_ref: String,
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
    pub raw_patch: String,
    pub changed_files: Vec<ChangedFile>,
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{stripped}"));
        }
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn normalize_path(path: &Path) -> PathBuf {
    if path.exists() {
        strip_verbatim_prefix(dunce_canonicalize(path))
    } else {
        strip_verbatim_prefix(path.to_path_buf())
    }
}

fn fnv1a_32_hex(input: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in input.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

fn sanitize_short_id(short_id: &str) -> String {
    let mut out = String::with_capacity(short_id.len().min(32));
    for ch in short_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "wt".to_string()
    } else {
        trimmed
    }
}

/// Computes the default short worktree path under `%LOCALAPPDATA%\Tylos\worktrees\<repo-hash-8>\<short-id>`.
pub fn default_worktree_path(repo_root: &Path, short_id: &str) -> PathBuf {
    let canon = normalize_path(repo_root);
    let canon_key = canon.to_string_lossy();
    #[cfg(windows)]
    let hash_input = canon_key.to_ascii_lowercase();
    #[cfg(not(windows))]
    let hash_input = canon_key.into_owned();

    let repo_hash = fnv1a_32_hex(&hash_input);
    let safe_id = sanitize_short_id(short_id);
    let local_app_data = dirs::data_local_dir().unwrap_or_else(std::env::temp_dir);
    strip_verbatim_prefix(
        local_app_data
            .join("Tylos")
            .join("worktrees")
            .join(repo_hash)
            .join(safe_id),
    )
}

/// Computes a repo-local worktree path under `<repo_root>/.tylos-worktrees/<short-id>`.
pub fn local_worktree_path(repo_root: &Path, short_id: &str) -> PathBuf {
    let canon = normalize_path(repo_root);
    let safe_id = sanitize_short_id(short_id);
    strip_verbatim_prefix(canon.join(".tylos-worktrees").join(safe_id))
}

fn run_git_stdout(repo_root: &Path, args: &[&str], readonly: bool) -> Result<String> {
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
    Ok(stdout)
}

fn run_git_combined(repo_root: &Path, args: &[&str]) -> Result<String> {
    let output = git_cmd_with_locks(repo_root, false)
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
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => Ok(String::new()),
        (false, true) => Ok(stdout),
        (true, false) => Ok(stderr),
        (false, false) => Ok(format!("{stdout}\n{stderr}")),
    }
}

fn git_succeeds(repo_root: &Path, args: &[&str], readonly: bool) -> bool {
    git_cmd_with_locks(repo_root, readonly)
        .args(args)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Lists all registered worktrees for `repo_root` via `git worktree list --porcelain`.
pub fn list_worktrees(repo_root: &Path) -> Result<Vec<WorktreeInfo>> {
    let raw = run_git_stdout(repo_root, &["worktree", "list", "--porcelain"], true)?;
    let mut worktrees = Vec::new();
    let mut current: Option<WorktreeInfo> = None;

    let flush = |slot: &mut Option<WorktreeInfo>, list: &mut Vec<WorktreeInfo>| {
        if let Some(mut info) = slot.take() {
            info.is_main = list.is_empty();
            list.push(info);
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            flush(&mut current, &mut worktrees);
            continue;
        }
        if let Some(path_str) = trimmed.strip_prefix("worktree ") {
            flush(&mut current, &mut worktrees);
            let path = normalize_path(Path::new(path_str));
            current = Some(WorktreeInfo {
                path,
                head_sha: String::new(),
                branch: None,
                is_main: false,
                is_bare: false,
                is_detached: false,
                is_locked: false,
                is_prunable: false,
            });
        } else if let Some(info) = current.as_mut() {
            if let Some(sha) = trimmed.strip_prefix("HEAD ") {
                info.head_sha = sha.trim().to_string();
            } else if let Some(bref) = trimmed.strip_prefix("branch ") {
                let b = bref.trim();
                let short = b.strip_prefix("refs/heads/").unwrap_or(b).to_string();
                info.branch = Some(short);
            } else if trimmed == "bare" {
                info.is_bare = true;
            } else if trimmed == "detached" {
                info.is_detached = true;
            } else if trimmed == "locked" || trimmed.starts_with("locked ") {
                info.is_locked = true;
            } else if trimmed == "prunable" || trimmed.starts_with("prunable ") {
                info.is_prunable = true;
            }
        }
    }
    flush(&mut current, &mut worktrees);

    Ok(worktrees)
}

/// Creates a new Git worktree (creating `branch` if it does not exist locally, or attaching it if it does)
/// and applies `setup` hooks (`.env*` file copies, optional NTFS junctions / Unix symlinks, optional command).
pub fn create_worktree(
    repo_root: &Path,
    branch: &str,
    base_ref: Option<&str>,
    target_dir: Option<&Path>,
    setup: &WorktreeSetupOptions,
) -> Result<WorktreeInfo> {
    let branch = branch.trim();
    if branch.is_empty() {
        bail!("worktree branch name cannot be empty");
    }

    let canon_root = normalize_path(repo_root);
    let dest_path = match target_dir {
        Some(dir) => {
            if dir.is_relative() {
                strip_verbatim_prefix(canon_root.join(dir))
            } else {
                strip_verbatim_prefix(dir.to_path_buf())
            }
        }
        None => default_worktree_path(&canon_root, branch),
    };

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("failed to create worktree parent dir {}", parent.display())
        })?;
    }

    let dest_str = dest_path.to_string_lossy().into_owned();
    let ref_name = format!("refs/heads/{branch}");
    let branch_exists = git_succeeds(&canon_root, &["show-ref", "--verify", "--quiet", &ref_name], true);

    if branch_exists {
        run_git_stdout(&canon_root, &["worktree", "add", &dest_str, branch], false)?;
    } else if let Some(base) = base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        run_git_stdout(
            &canon_root,
            &["worktree", "add", "-b", branch, &dest_str, base],
            false,
        )?;
    } else {
        run_git_stdout(
            &canon_root,
            &["worktree", "add", "-b", branch, &dest_str],
            false,
        )?;
    }

    let canon_dest = normalize_path(&dest_path);
    if let Err(setup_err) = apply_worktree_setup(&canon_root, &canon_dest, setup) {
        let rollback_branch = if branch_exists { None } else { Some(branch) };
        let _ = remove_worktree(&canon_root, &canon_dest, true, rollback_branch);
        let _ = prune_worktrees(&canon_root);
        return Err(setup_err);
    }

    let list = list_worktrees(&canon_root)?;
    if let Some(found) = list
        .into_iter()
        .find(|w| w.path == canon_dest || w.branch.as_deref() == Some(branch))
    {
        return Ok(found);
    }

    let head_sha = run_git_stdout(&canon_dest, &["rev-parse", "HEAD"], true)
        .unwrap_or_default()
        .trim()
        .to_string();

    Ok(WorktreeInfo {
        path: canon_dest,
        head_sha,
        branch: Some(branch.to_string()),
        is_main: false,
        is_bare: false,
        is_detached: false,
        is_locked: false,
        is_prunable: false,
    })
}

fn apply_worktree_setup(
    repo_root: &Path,
    worktree_path: &Path,
    setup: &WorktreeSetupOptions,
) -> Result<()> {
    if setup.copy_env_files
        && let Ok(entries) = fs::read_dir(repo_root)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with(".env") {
                continue;
            }
            let src = entry.path();
            let Ok(meta) = fs::symlink_metadata(&src) else {
                continue;
            };
            // Copy regular `.env*` files only — never directories.
            if !meta.is_file() {
                continue;
            }
            let dst = worktree_path.join(&name);
            if !dst.exists() {
                fs::copy(&src, &dst).with_context(|| {
                    format!("failed to copy {} to {}", src.display(), dst.display())
                })?;
            }
        }
    }

    if setup.junction_heavy_dirs {
        let defaults = ["node_modules", ".venv"];
        let dir_names: Vec<&str> = if setup.heavy_dir_names.is_empty() {
            defaults.to_vec()
        } else {
            setup.heavy_dir_names.iter().map(String::as_str).collect()
        };

        for dir_name in dir_names {
            let trimmed = dir_name.trim();
            if trimmed.is_empty() || trimmed == ".git" || trimmed == "target" {
                continue;
            }
            let src = repo_root.join(trimmed);
            let dst = worktree_path.join(trimmed);
            if src.is_dir() && fs::symlink_metadata(&dst).is_err() {
                create_dir_link(&src, &dst)?;
                ensure_linked_dir_excluded_in_git(repo_root, worktree_path, trimmed);
            }
        }
    }

    if let Some(cmd_line) = setup
        .custom_hook_cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        run_setup_hook_command(worktree_path, cmd_line)?;
    }

    // Apply project-level `.tylos/project.toml` copy_globs and fire `WorktreeSetup` lifecycle hooks.
    if let Ok(proj_cfg) = ProjectConfig::load_for_project(repo_root) {
        for pat in &proj_cfg.worktree_setup.copy_globs {
            let trimmed = pat.trim();
            if trimmed.is_empty() || trimmed.contains("..") {
                continue;
            }
            let src = repo_root.join(trimmed);
            let dst = worktree_path.join(trimmed);
            if src.is_file() && !dst.exists() {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::copy(&src, &dst);
            }
        }
    }
    let _ = run_lifecycle_hooks(
        worktree_path,
        HookEventKind::WorktreeSetup,
        None,
        &serde_json::json!({
            "event": "worktree_setup",
            "repo_root": repo_root.display().to_string(),
            "worktree_path": worktree_path.display().to_string(),
        }),
    );

    Ok(())
}

fn create_dir_link(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "mklink", "/J"])
            .arg(dst)
            .arg(src)
            .creation_flags(CREATE_NO_WINDOW);
        let output = cmd.output().with_context(|| {
            format!(
                "failed to spawn mklink /J from {} to {}",
                dst.display(),
                src.display()
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "mklink /J failed ({} -> {}): {} {}",
                dst.display(),
                src.display(),
                stdout.trim(),
                stderr.trim()
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(src, dst).with_context(|| {
            format!(
                "failed to symlink {} -> {}",
                dst.display(),
                src.display()
            )
        })
    }
}

/// Ensures a linked heavy directory (`node_modules`, `.venv`, etc.) created in `worktree_path`
/// does not appear as an untracked symlink in `git status`.
///
/// On Unix (macOS/Linux), `.gitignore` rules with a trailing slash (e.g. `node_modules/`) only
/// match real directories, not symlinks (mode `120000`). If Git reports the newly linked untracked
/// path in `git status --porcelain`, append `/<rel>` (without trailing slash) to the repository's
/// local `.git/info/exclude` so `git status`, `git add -A`, and clean `remove_worktree` stay clean
/// without modifying tracked `.gitignore` files.
fn ensure_linked_dir_excluded_in_git(repo_root: &Path, worktree_path: &Path, dir_name: &str) {
    let rel = dir_name.replace('\\', "/");
    let rel = rel.trim_matches('/');
    if rel.is_empty() {
        return;
    }

    // Never exclude tracked paths.
    if git_succeeds(repo_root, &["ls-files", "--error-unmatch", "--", rel], true) {
        return;
    }

    // Only write `.git/info/exclude` if Git actually flags the linked path in `git status`.
    let Ok(status) = run_git_stdout(worktree_path, &["status", "--porcelain", "--", rel], true)
    else {
        return;
    };
    if status.trim().is_empty() {
        return;
    }

    let Ok(exclude_raw) = run_git_stdout(repo_root, &["rev-parse", "--git-path", "info/exclude"], true)
    else {
        return;
    };
    let exclude_trimmed = exclude_raw.trim();
    if exclude_trimmed.is_empty() {
        return;
    }
    let exclude_path = {
        let p = PathBuf::from(exclude_trimmed);
        if p.is_absolute() {
            p
        } else {
            repo_root.join(p)
        }
    };

    let pattern = format!("/{rel}");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing
        .lines()
        .any(|line| line.trim() == pattern || line.trim() == rel)
    {
        return;
    }

    if let Some(parent) = exclude_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&pattern);
    updated.push('\n');
    let _ = fs::write(&exclude_path, updated);
}

fn run_setup_hook_command(worktree_path: &Path, cmd_line: &str) -> Result<()> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd_line]);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.args(["-c", cmd_line]);
        c
    };

    cmd.current_dir(worktree_path);
    let output = cmd
        .output()
        .with_context(|| format!("failed to run setup hook `{cmd_line}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "worktree setup hook `{cmd_line}` failed: {} {}",
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Recursively walks `dir` without following symlinks or NTFS junctions, and unlinks every
/// nested junction/symlink reparse point without ever descending into or modifying its target.
fn unlink_reparse_points_recursive(dir: &Path) -> Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if is_reparse_or_symlink(&meta) {
                if fs::remove_dir(&child).is_err() {
                    fs::remove_file(&child).with_context(|| {
                        format!("failed to unlink junction/symlink {}", child.display())
                    })?;
                }
            } else if meta.is_dir() && entry.file_name() != ".git" {
                stack.push(child);
            }
        }
    }
    Ok(())
}

/// Removes a directory tree safely without ever traversing or deleting inside symlinks or NTFS junctions.
fn safe_remove_dir_all_no_follow(dir: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if is_reparse_or_symlink(&meta) {
        if fs::remove_dir(dir).is_err() {
            fs::remove_file(dir)?;
        }
        return Ok(());
    }
    if !meta.is_dir() {
        fs::remove_file(dir)?;
        return Ok(());
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let child = entry.path();
            safe_remove_dir_all_no_follow(&child)?;
        }
    }
    fs::remove_dir(dir)?;
    Ok(())
}

/// Removes a linked worktree safely: unlinks any NTFS junctions / symlinks BEFORE running
/// `git worktree remove` so junction targets (`node_modules`, `.venv`, etc.) are never modified,
/// and optionally deletes the local branch afterwards.
pub fn remove_worktree(
    repo_root: &Path,
    worktree_path: &Path,
    force: bool,
    delete_branch: Option<&str>,
) -> Result<()> {
    let canon_root = normalize_path(repo_root);
    let canon_wt = normalize_path(worktree_path);

    if canon_wt == canon_root {
        bail!(
            "refusing to remove main repository worktree at {}",
            canon_wt.display()
        );
    }
    if let Ok(wts) = list_worktrees(&canon_root)
        && wts.iter().any(|w| w.is_main && w.path == canon_wt)
    {
        bail!(
            "refusing to remove main repository worktree at {}",
            canon_wt.display()
        );
    }

    if !force && canon_wt.exists() {
        if let Ok(wts) = list_worktrees(&canon_root)
            && wts.iter().any(|w| w.path == canon_wt && w.is_locked)
        {
            bail!(
                "worktree at {} is locked; unlock it or pass force=true to remove",
                canon_wt.display()
            );
        }
        let dirty = run_git_stdout(&canon_wt, &["status", "--porcelain", "-uall"], true)?;
        if !dirty.trim().is_empty() {
            bail!(
                "worktree at {} contains modified or untracked files; pass force=true to remove",
                canon_wt.display()
            );
        }
    }

    if canon_wt.exists() {
        // Fire project `teardown_command` and `WorktreeTeardown` hooks before unlinking/removing.
        if let Ok(proj_cfg) = ProjectConfig::load_for_project(&canon_root)
            && let Some(teardown_cmd) = proj_cfg
                .worktree_setup
                .teardown_command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let _ = run_setup_hook_command(&canon_wt, teardown_cmd);
        }
        let _ = run_lifecycle_hooks(
            &canon_wt,
            HookEventKind::WorktreeTeardown,
            None,
            &serde_json::json!({
                "event": "worktree_teardown",
                "repo_root": canon_root.display().to_string(),
                "worktree_path": canon_wt.display().to_string(),
            }),
        );
        unlink_reparse_points_recursive(&canon_wt)?;
    }

    let wt_arg = canon_wt.to_string_lossy().into_owned();
    let remove_res = if force {
        run_git_stdout(&canon_root, &["worktree", "remove", "--force", &wt_arg], false)
    } else {
        run_git_stdout(&canon_root, &["worktree", "remove", &wt_arg], false)
    };

    if let Err(err) = remove_res {
        if force {
            if canon_wt.exists() {
                unlink_reparse_points_recursive(&canon_wt)?;
                safe_remove_dir_all_no_follow(&canon_wt)?;
            }
            let _ = prune_worktrees(&canon_root);
        } else {
            return Err(err);
        }
    } else if canon_wt.exists() {
        unlink_reparse_points_recursive(&canon_wt)?;
        let _ = safe_remove_dir_all_no_follow(&canon_wt);
    }

    if let Some(branch) = delete_branch.map(str::trim).filter(|s| !s.is_empty()) {
        let flag = if force { "-D" } else { "-d" };
        run_git_stdout(&canon_root, &["branch", flag, branch], false)?;
    }

    Ok(())
}

/// Prunes stale worktree administrative metadata (`git worktree prune -v`).
pub fn prune_worktrees(repo_root: &Path) -> Result<String> {
    let canon_root = normalize_path(repo_root);
    run_git_combined(&canon_root, &["worktree", "prune", "-v"])
}

fn resolve_merge_base(worktree_path: &Path, base_ref: &str) -> String {
    let has_head = git_succeeds(worktree_path, &["rev-parse", "--verify", "HEAD"], true);
    if has_head
        && let Ok(mb) = run_git_stdout(worktree_path, &["merge-base", base_ref, "HEAD"], true)
    {
        let trimmed = mb.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if git_succeeds(worktree_path, &["rev-parse", "--verify", base_ref], true) {
        return base_ref.to_string();
    }
    EMPTY_TREE_SHA.to_string()
}

fn list_untracked_files(worktree_path: &Path) -> Vec<String> {
    let Ok(out) = run_git_stdout(
        worktree_path,
        &["ls-files", "--others", "--exclude-standard"],
        true,
    ) else {
        return Vec::new();
    };
    out.lines()
        .map(|l| l.trim().replace('\\', "/"))
        .filter(|s| !s.is_empty())
        .collect()
}

fn count_untracked_added_lines(worktree_path: &Path, rel_path: &str) -> usize {
    let full = worktree_path.join(rel_path);
    let Ok(bytes) = fs::read(&full) else {
        return 0;
    };
    let probe = bytes.len().min(2048);
    if bytes[..probe].contains(&0) {
        return 0;
    }
    String::from_utf8_lossy(&bytes).lines().count()
}

fn parse_numstat_totals(numstat_out: &str) -> (usize, usize) {
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for line in numstat_out.lines() {
        let mut parts = line.split('\t');
        let add = parts.next().unwrap_or("0").trim().parse::<usize>().unwrap_or(0);
        let del = parts.next().unwrap_or("0").trim().parse::<usize>().unwrap_or(0);
        additions += add;
        deletions += del;
    }
    (additions, deletions)
}

/// Computes the full diff of a worktree (committed + staged + unstaged + untracked)
/// relative to `git merge-base <base_ref> HEAD`, so newer unrelated commits on `base_ref`
/// never appear as spurious deletions.
pub fn diff_worktree_vs_base(worktree_path: &Path, base_ref: &str) -> Result<WorktreeDiffSummary> {
    let canon_wt = normalize_path(worktree_path);
    let compare_ref = resolve_merge_base(&canon_wt, base_ref);

    let mut raw_patch =
        run_git_stdout(&canon_wt, &["diff", "--no-color", "--unified=3", &compare_ref], true)?;

    let numstat = run_git_stdout(
        &canon_wt,
        &["diff", "--numstat", "--no-renames", &compare_ref],
        true,
    )?;
    let (mut additions, deletions) = parse_numstat_totals(&numstat);

    let name_status = run_git_stdout(
        &canon_wt,
        &["diff", "--name-status", "--no-renames", &compare_ref],
        true,
    )?;

    let mut changed_files = Vec::new();
    let mut seen_paths = HashSet::new();

    for line in name_status.lines() {
        let Some((code, raw_path)) = line.split_once('\t') else {
            continue;
        };
        let path = raw_path.trim().replace('\\', "/");
        if path.is_empty() {
            continue;
        }
        let status = match code.trim().chars().next().unwrap_or('M') {
            'A' => FileStatus::Added,
            'D' => FileStatus::Deleted,
            'R' | 'C' => FileStatus::Renamed,
            'U' => FileStatus::Conflicted,
            _ => FileStatus::Modified,
        };
        seen_paths.insert(path.clone());
        changed_files.push(ChangedFile { path, status });
    }

    for rel_path in list_untracked_files(&canon_wt) {
        if !seen_paths.insert(rel_path.clone()) {
            continue;
        }
        if let Ok(extra_patch) = build_untracked_diff(&canon_wt, &rel_path) {
            if !raw_patch.is_empty() && !raw_patch.ends_with('\n') {
                raw_patch.push('\n');
            }
            raw_patch.push_str(&extra_patch);
        }
        additions += count_untracked_added_lines(&canon_wt, &rel_path);
        changed_files.push(ChangedFile {
            path: rel_path,
            status: FileStatus::Untracked,
        });
    }

    changed_files.sort_by(|a, b| a.path.cmp(&b.path));
    let files_changed = changed_files.len();

    Ok(WorktreeDiffSummary {
        base_ref: base_ref.to_string(),
        files_changed,
        additions,
        deletions,
        raw_patch,
        changed_files,
    })
}

fn ensure_clean_tracked(path: &Path, label: &str) -> Result<()> {
    let status = run_git_stdout(path, &["status", "--porcelain", "--untracked-files=no"], true)?;
    if !status.trim().is_empty() {
        bail!(
            "{label} at {} has uncommitted staged/unstaged changes",
            path.display()
        );
    }
    Ok(())
}

fn checkout_branch_if_needed(repo_root: &Path, branch: &str) -> Result<()> {
    let current = run_git_stdout(repo_root, &["symbolic-ref", "--short", "HEAD"], true)
        .unwrap_or_default();
    if current.trim() != branch {
        run_git_stdout(repo_root, &["checkout", branch], false)?;
    }
    Ok(())
}

/// Integrates `worktree_branch` into `target_branch` using `Merge`, `Squash`, or `Rebase`.
/// For `Rebase`, locates the linked worktree holding `worktree_branch`, runs `git rebase` inside
/// that worktree (aborting cleanly on conflict), and fast-forwards `target_branch` in `repo_root`.
pub fn merge_worktree_branch(
    repo_root: &Path,
    worktree_branch: &str,
    target_branch: &str,
    strategy: MergeStrategy,
    commit_message: Option<&str>,
) -> Result<String> {
    let canon_root = normalize_path(repo_root);
    let worktree_branch = worktree_branch.trim();
    let target_branch = target_branch.trim();
    if worktree_branch.is_empty() || target_branch.is_empty() {
        bail!("worktree_branch and target_branch must be non-empty");
    }

    ensure_clean_tracked(&canon_root, "repository")?;

    // Run `PreMerge` lifecycle hooks; a blocking hook exiting with code 2 aborts the merge cleanly.
    let pre_merge_results = run_lifecycle_hooks(
        &canon_root,
        HookEventKind::PreMerge,
        Some(worktree_branch),
        &serde_json::json!({
            "event": "pre_merge",
            "repo_root": canon_root.display().to_string(),
            "worktree_branch": worktree_branch,
            "target_branch": target_branch,
            "strategy": format!("{strategy:?}"),
        }),
    );
    if let Some(blocker) = pre_merge_results.iter().find(|r| r.blocked) {
        let detail = if !blocker.stderr.trim().is_empty() {
            blocker.stderr.trim()
        } else if !blocker.stdout.trim().is_empty() {
            blocker.stdout.trim()
        } else {
            "blocked by PreMerge lifecycle hook (exit code 2)"
        };
        bail!("Merge aborted by PreMerge hook `{}`: {detail}", blocker.command);
    }

    let msg = commit_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Merge branch '{worktree_branch}' into {target_branch}"));

    match strategy {
        MergeStrategy::Merge => {
            checkout_branch_if_needed(&canon_root, target_branch)?;
            if let Err(err) = run_git_stdout(
                &canon_root,
                &["merge", "--no-ff", "-m", &msg, worktree_branch],
                false,
            ) {
                let _ = run_git_stdout(&canon_root, &["merge", "--abort"], false);
                return Err(err);
            }
        }
        MergeStrategy::Squash => {
            checkout_branch_if_needed(&canon_root, target_branch)?;
            if let Err(err) =
                run_git_stdout(&canon_root, &["merge", "--squash", worktree_branch], false)
            {
                let _ = run_git_stdout(&canon_root, &["reset", "--merge"], false);
                return Err(err);
            }
            // Only commit if squash produced staged index changes.
            let nothing_staged =
                git_succeeds(&canon_root, &["diff", "--cached", "--quiet"], true);
            if !nothing_staged {
                git_commit(&canon_root, &msg)?;
            }
        }
        MergeStrategy::Rebase => {
            let linked_wt = list_worktrees(&canon_root)?
                .into_iter()
                .find(|w| !w.is_bare && w.branch.as_deref() == Some(worktree_branch));

            if let Some(wt) = linked_wt {
                ensure_clean_tracked(&wt.path, "linked worktree")?;
                if let Err(err) = run_git_stdout(&wt.path, &["rebase", target_branch], false) {
                    let _ = run_git_stdout(&wt.path, &["rebase", "--abort"], false);
                    return Err(err);
                }
            } else {
                checkout_branch_if_needed(&canon_root, worktree_branch)?;
                if let Err(err) = run_git_stdout(&canon_root, &["rebase", target_branch], false) {
                    let _ = run_git_stdout(&canon_root, &["rebase", "--abort"], false);
                    return Err(err);
                }
            }

            checkout_branch_if_needed(&canon_root, target_branch)?;
            run_git_stdout(&canon_root, &["merge", "--ff-only", worktree_branch], false)?;
        }
    }

    let sha = run_git_stdout(&canon_root, &["rev-parse", "--short", "HEAD"], true)?;
    Ok(sha.trim().to_string())
}

/// Lightweight status summary for background worktrees (`+N -M`, dirty count, ahead/behind).
pub fn worktree_status_summary(
    worktree_path: &Path,
    base_ref: Option<&str>,
) -> Result<WorktreeStatusSummary> {
    let canon_wt = normalize_path(worktree_path);

    let branch = match run_git_stdout(&canon_wt, &["symbolic-ref", "--short", "HEAD"], true) {
        Ok(b) if !b.trim().is_empty() => b.trim().to_string(),
        _ => {
            let sha = run_git_stdout(&canon_wt, &["rev-parse", "--short", "HEAD"], true)
                .unwrap_or_else(|_| "HEAD".to_string());
            format!("detached@{}", sha.trim())
        }
    };

    let status_out = run_git_stdout(&canon_wt, &["status", "--porcelain=v1", "-uall"], true)?;
    let dirty_files = status_out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();

    let (ahead, behind) = {
        let rev_target = base_ref.unwrap_or("@{u}");
        let range = format!("{rev_target}...HEAD");
        match run_git_stdout(&canon_wt, &["rev-list", "--left-right", "--count", &range], true) {
            Ok(out) => {
                let mut parts = out.split_whitespace();
                let b = parts.next().unwrap_or("0").parse::<usize>().unwrap_or(0);
                let a = parts.next().unwrap_or("0").parse::<usize>().unwrap_or(0);
                (a, b)
            }
            Err(_) => (0, 0),
        }
    };

    let (mut additions, deletions) = if let Some(base) = base_ref {
        let compare_ref = resolve_merge_base(&canon_wt, base);
        let numstat = run_git_stdout(
            &canon_wt,
            &["diff", "--numstat", "--no-renames", &compare_ref],
            true,
        )
        .unwrap_or_default();
        parse_numstat_totals(&numstat)
    } else if git_succeeds(&canon_wt, &["rev-parse", "--verify", "HEAD"], true) {
        let numstat = run_git_stdout(
            &canon_wt,
            &["diff", "--numstat", "--no-renames", "HEAD"],
            true,
        )
        .unwrap_or_default();
        parse_numstat_totals(&numstat)
    } else {
        let numstat = run_git_stdout(&canon_wt, &["diff", "--numstat", "--no-renames"], true)
            .unwrap_or_default();
        parse_numstat_totals(&numstat)
    };

    for rel_path in list_untracked_files(&canon_wt) {
        additions += count_untracked_added_lines(&canon_wt, &rel_path);
    }

    Ok(WorktreeStatusSummary {
        path: canon_wt,
        branch,
        dirty_files,
        additions,
        deletions,
        ahead,
        behind,
    })
}

/// Entry inside a coordinated multi-repository worktree set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiRepoWorktreeEntry {
    pub repo_root: PathBuf,
    pub worktree: WorktreeInfo,
}

/// Coordinated worktrees created across multiple repositories on the same branch name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiRepoWorktreeSet {
    pub branch: String,
    pub entries: Vec<MultiRepoWorktreeEntry>,
}

/// Creates a synchronized worktree across every repository in `repos` using the same `branch_name`.
/// If creating a worktree in any repository fails, all previously created worktrees in this batch
/// are atomically rolled back (removed along with their newly created branch) before returning the error.
pub fn create_multi_repo_worktrees(
    repos: &[PathBuf],
    branch_name: &str,
    base_branch: Option<&str>,
    setup: &WorktreeSetupOptions,
) -> Result<MultiRepoWorktreeSet> {
    if repos.is_empty() {
        bail!("at least one repository is required for multi-repo worktree creation");
    }
    let branch_trimmed = branch_name.trim();
    if branch_trimmed.is_empty() {
        bail!("branch_name must be non-empty");
    }

    let mut created: Vec<(MultiRepoWorktreeEntry, bool)> = Vec::with_capacity(repos.len());
    for repo in repos {
        let canon_repo = normalize_path(repo);
        let existed_before = git_succeeds(
            &canon_repo,
            &["rev-parse", "--verify", &format!("refs/heads/{branch_trimmed}")],
            true,
        );
        match create_worktree(&canon_repo, branch_trimmed, base_branch, None, setup) {
            Ok(info) => {
                created.push((
                    MultiRepoWorktreeEntry {
                        repo_root: canon_repo,
                        worktree: info,
                    },
                    existed_before,
                ));
            }
            Err(err) => {
                // Transactional rollback of any worktrees created earlier in this call,
                // preserving each repo's own pre-existing branch state.
                for (entry, repo_branch_existed) in created.into_iter().rev() {
                    let del_branch = if repo_branch_existed {
                        None
                    } else {
                        Some(branch_trimmed)
                    };
                    let _ = remove_worktree(
                        &entry.repo_root,
                        &entry.worktree.path,
                        true,
                        del_branch,
                    );
                }
                return Err(err).with_context(|| {
                    format!(
                        "multi-repo worktree creation failed for {}; rolled back earlier worktrees",
                        repo.display()
                    )
                });
            }
        }
    }

    Ok(MultiRepoWorktreeSet {
        branch: branch_trimmed.to_string(),
        entries: created.into_iter().map(|(e, _)| e).collect(),
    })
}

/// Removes all worktrees belonging to a [`MultiRepoWorktreeSet`].
pub fn remove_multi_repo_worktrees(
    set: &MultiRepoWorktreeSet,
    force: bool,
    delete_branch: bool,
) -> Result<()> {
    let mut first_err: Option<anyhow::Error> = None;
    for entry in &set.entries {
        let del = if delete_branch {
            Some(set.branch.as_str())
        } else {
            None
        };
        if let Err(err) = remove_worktree(&entry.repo_root, &entry.worktree.path, force, del)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Applies Git cone-mode sparse checkout to `worktree_path` for fast, lightweight monorepo checkouts.
pub fn apply_sparse_checkout(worktree_path: &Path, directories: &[String]) -> Result<()> {
    let clean_dirs: Vec<String> = directories
        .iter()
        .map(|d| d.trim().replace('\\', "/").trim_matches('/').to_string())
        .filter(|d| !d.is_empty() && !d.contains(".."))
        .collect();
    if clean_dirs.is_empty() {
        return Ok(());
    }
    run_git_combined(worktree_path, &["sparse-checkout", "init", "--cone"])?;
    let mut args: Vec<&str> = Vec::with_capacity(clean_dirs.len() + 2);
    args.push("sparse-checkout");
    args.push("set");
    for d in &clean_dirs {
        args.push(d.as_str());
    }
    run_git_combined(worktree_path, &args)?;
    Ok(())
}

/// Cleanup & disk-usage metadata for one Git worktree (powers Orca-style Workspace Cleanup).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCleanupCandidate {
    pub path: PathBuf,
    pub branch: String,
    pub is_main: bool,
    pub is_locked: bool,
    pub is_prunable: bool,
    pub is_dirty: bool,
    pub dirty_files: usize,
    pub ahead: usize,
    pub behind: usize,
    pub is_merged: bool,
    pub size_bytes: u64,
    pub last_activity_unix: u64,
}

/// Recursively computes total file size under `root` while strictly skipping symlinks & Windows
/// NTFS junctions / reparse points (prevents double-counting shared `node_modules`).
pub fn measure_dir_size_no_reparse(root: &Path) -> u64 {
    fn walk(dir: &Path, depth: usize, acc: &mut u64) {
        if depth == 0 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            #[cfg(windows)]
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_file() {
                *acc = acc.saturating_add(meta.len());
            } else if meta.is_dir() {
                walk(&p, depth - 1, acc);
            }
        }
    }
    let mut total = 0u64;
    if root.is_dir() {
        walk(root, 12, &mut total);
    }
    total
}

/// Scans all worktrees for `repo_root` with disk usage, git cleanliness, merged status, and recency.
pub fn scan_worktree_cleanup_candidates(
    repo_root: &Path,
    base_branch: Option<&str>,
) -> Result<Vec<WorktreeCleanupCandidate>> {
    let wts = list_worktrees(repo_root)?;
    let base_ref = base_branch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let merged_raw = run_git_stdout(repo_root, &["branch", "--merged", base_ref], true)
        .unwrap_or_default();
    let merged_branches: HashSet<String> = merged_raw
        .lines()
        .map(|l| l.trim().trim_start_matches('*').trim_start_matches('+').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut out = Vec::with_capacity(wts.len());
    for wt in wts {
        let branch = wt.branch.clone().unwrap_or_else(|| "detached".to_string());
        let (dirty_files, ahead, behind) = if wt.path.is_dir() {
            worktree_status_summary(&wt.path, Some(base_ref))
                .map(|s| (s.dirty_files, s.ahead, s.behind))
                .unwrap_or((0, 0, 0))
        } else {
            (0, 0, 0)
        };
        let size_bytes = if wt.path.is_dir() && !wt.is_main {
            measure_dir_size_no_reparse(&wt.path)
        } else {
            0
        };
        let last_activity_unix = fs::metadata(&wt.path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let is_merged = !wt.is_main && merged_branches.contains(&branch);

        out.push(WorktreeCleanupCandidate {
            path: wt.path,
            branch,
            is_main: wt.is_main,
            is_locked: wt.is_locked,
            is_prunable: wt.is_prunable,
            is_dirty: dirty_files > 0,
            dirty_files,
            ahead,
            behind,
            is_merged,
            size_bytes,
            last_activity_unix,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{commit, stage_all};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = safe_remove_dir_all_no_follow(&self.0);
        }
    }

    fn make_temp_repo(label: &str) -> (TempDirGuard, PathBuf, String) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("tylos_wt_{label}_{nanos}"));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();

        run_git_stdout(&repo, &["init"], false).unwrap();
        run_git_stdout(&repo, &["config", "user.name", "Tylos Tester"], false).unwrap();
        run_git_stdout(&repo, &["config", "user.email", "tester@tylos.dev"], false).unwrap();

        fs::write(repo.join("main.txt"), "line 1\nline 2\nline 3\n").unwrap();
        stage_all(&repo).unwrap();
        commit(&repo, "chore: initial commit").unwrap();

        let main_branch = run_git_stdout(&repo, &["symbolic-ref", "--short", "HEAD"], true)
            .unwrap()
            .trim()
            .to_string();

        (TempDirGuard(root), normalize_path(&repo), main_branch)
    }

    #[test]
    fn computes_short_deterministic_worktree_paths() {
        let (_guard, repo, _) = make_temp_repo("paths");
        let p1 = default_worktree_path(&repo, "task-01");
        let p2 = default_worktree_path(&repo, "task-01");
        assert_eq!(p1, p2);
        let s = p1.to_string_lossy();
        assert!(!s.starts_with(r"\\?\"));
        assert!(s.contains("Tylos"));
        assert!(s.contains("worktrees"));

        let local = local_worktree_path(&repo, "task/02");
        assert!(local.ends_with(Path::new(".tylos-worktrees").join("task-02")));
    }

    #[test]
    fn creates_lists_junctions_safely_and_removes_without_touching_target() {
        let (guard, repo, main_branch) = make_temp_repo("setup_remove");

        // Ignore .env*, node_modules, target as in real repos, and commit .gitignore.
        fs::write(repo.join(".gitignore"), ".env*\nnode_modules/\ntarget/\n").unwrap();
        stage_all(&repo).unwrap();
        commit(&repo, "chore: add gitignore").unwrap();

        // Create .env, .env.local, a directory named .env.dir (must NOT be copied),
        // heavy node_modules (must be junctioned, NOT copied), and target (must NOT be copied).
        fs::write(repo.join(".env"), "API_KEY=secret\n").unwrap();
        fs::write(repo.join(".env.local"), "DEBUG=1\n").unwrap();
        fs::create_dir_all(repo.join(".env.dir")).unwrap();

        let node_modules = repo.join("node_modules");
        fs::create_dir_all(node_modules.join("pkg")).unwrap();
        let nm_marker = node_modules.join("pkg").join("index.js");
        fs::write(&nm_marker, "module.exports = 42;\n").unwrap();

        let target_dir = repo.join("target");
        fs::create_dir_all(target_dir.join("debug")).unwrap();
        fs::write(target_dir.join("debug").join("app.bin"), b"bin").unwrap();

        let wt_dest = guard.0.join("wt_feat_a");
        let setup = WorktreeSetupOptions {
            copy_env_files: true,
            junction_heavy_dirs: true,
            heavy_dir_names: vec!["node_modules".to_string()],
            custom_hook_cmd: None,
        };

        let info = create_worktree(&repo, "feat/a", Some(&main_branch), Some(&wt_dest), &setup)
            .unwrap();
        assert_eq!(info.branch.as_deref(), Some("feat/a"));
        assert!(!info.is_main);
        assert!(wt_dest.join(".env").is_file());
        assert!(wt_dest.join(".env.local").is_file());
        assert!(!wt_dest.join(".env.dir").exists());
        assert!(!wt_dest.join("target").exists());

        // node_modules should exist in worktree as a junction/symlink pointing to repo/node_modules.
        let wt_nm = wt_dest.join("node_modules");
        let wt_nm_meta = fs::symlink_metadata(&wt_nm).unwrap();
        assert!(is_reparse_or_symlink(&wt_nm_meta));
        assert!(wt_nm.join("pkg").join("index.js").is_file());

        let listed = list_worktrees(&repo).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed[0].is_main);
        assert!(!listed[1].is_main);
        assert_eq!(listed[1].branch.as_deref(), Some("feat/a"));

        // Removing clean worktree (force=false) unlinks junction without deleting original target!
        remove_worktree(&repo, &wt_dest, false, None).unwrap();
        assert!(!wt_dest.exists());
        assert!(nm_marker.is_file());

        // Reattaching existing branch works, and force=false refuses untracked files while force=true
        // removes safely without touching the junction target.
        let wt_dest2 = guard.0.join("wt_feat_a_reattach");
        let reattached = create_worktree(&repo, "feat/a", None, Some(&wt_dest2), &setup).unwrap();
        assert_eq!(reattached.branch.as_deref(), Some("feat/a"));
        fs::write(wt_dest2.join("untracked_note.txt"), "keep me?").unwrap();

        assert!(remove_worktree(&repo, &wt_dest2, false, None).is_err());
        assert!(wt_dest2.join("node_modules").exists());

        remove_worktree(&repo, &wt_dest2, true, Some("feat/a")).unwrap();
        assert!(!wt_dest2.exists());
        assert!(nm_marker.is_file());
        assert_eq!(list_worktrees(&repo).unwrap().len(), 1);
    }

    #[test]
    fn diffs_vs_merge_base_ignoring_newer_base_commits_and_including_untracked() {
        let (guard, repo, main_branch) = make_temp_repo("diff_mb");
        let wt_dest = guard.0.join("wt_diff");

        create_worktree(
            &repo,
            "feat/diff",
            Some(&main_branch),
            Some(&wt_dest),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();

        // Advance base branch in main repo with an unrelated file; must NOT show up as deletion in worktree diff.
        fs::write(repo.join("unrelated_on_main.txt"), "hello main\n").unwrap();
        stage_all(&repo).unwrap();
        commit(&repo, "feat(main): unrelated base commit").unwrap();

        // In worktree: commit a change, modify a tracked file in working tree, and add an untracked file.
        fs::write(wt_dest.join("committed.txt"), "one\ntwo\n").unwrap();
        stage_all(&wt_dest).unwrap();
        commit(&wt_dest, "feat: add committed file").unwrap();

        fs::write(wt_dest.join("main.txt"), "line 1\nline 2 modified\nline 3\n").unwrap();
        fs::write(wt_dest.join("untracked.txt"), "u1\nu2\nu3\n").unwrap();

        let diff = diff_worktree_vs_base(&wt_dest, &main_branch).unwrap();
        assert_eq!(diff.files_changed, 3);
        // committed.txt (+2), main.txt (+1 -1), untracked.txt (+3) => +6 -1
        assert_eq!(diff.additions, 6);
        assert_eq!(diff.deletions, 1);
        assert!(diff.raw_patch.contains("committed.txt"));
        assert!(diff.raw_patch.contains("line 2 modified"));
        assert!(diff.raw_patch.contains("untracked.txt"));
        assert!(!diff.raw_patch.contains("unrelated_on_main.txt"));

        let status = worktree_status_summary(&wt_dest, Some(&main_branch)).unwrap();
        assert_eq!(status.branch, "feat/diff");
        assert_eq!(status.dirty_files, 2); // main.txt + untracked.txt
        assert_eq!(status.additions, 6);
        assert_eq!(status.deletions, 1);
        assert_eq!(status.ahead, 1);
        assert_eq!(status.behind, 1);

        remove_worktree(&repo, &wt_dest, true, Some("feat/diff")).unwrap();
    }

    #[test]
    fn merges_with_merge_squash_and_rebase_strategies_and_handles_conflicts() {
        let (guard, repo, main_branch) = make_temp_repo("merge_strategies");

        // 1. Merge (--no-ff)
        let wt_merge = guard.0.join("wt_merge");
        create_worktree(
            &repo,
            "feat/merge",
            Some(&main_branch),
            Some(&wt_merge),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        fs::write(wt_merge.join("m.txt"), "merged\n").unwrap();
        stage_all(&wt_merge).unwrap();
        commit(&wt_merge, "feat: merge file").unwrap();
        let sha1 = merge_worktree_branch(
            &repo,
            "feat/merge",
            &main_branch,
            MergeStrategy::Merge,
            Some("merge feat/merge"),
        )
        .unwrap();
        assert!(!sha1.is_empty());
        assert!(repo.join("m.txt").is_file());
        remove_worktree(&repo, &wt_merge, false, Some("feat/merge")).unwrap();

        // 2. Squash
        let wt_squash = guard.0.join("wt_squash");
        create_worktree(
            &repo,
            "feat/squash",
            Some(&main_branch),
            Some(&wt_squash),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        fs::write(wt_squash.join("s1.txt"), "s1\n").unwrap();
        stage_all(&wt_squash).unwrap();
        commit(&wt_squash, "wip 1").unwrap();
        fs::write(wt_squash.join("s2.txt"), "s2\n").unwrap();
        stage_all(&wt_squash).unwrap();
        commit(&wt_squash, "wip 2").unwrap();
        let sha2 = merge_worktree_branch(
            &repo,
            "feat/squash",
            &main_branch,
            MergeStrategy::Squash,
            Some("feat: squashed"),
        )
        .unwrap();
        assert!(!sha2.is_empty());
        assert!(repo.join("s1.txt").is_file());
        assert!(repo.join("s2.txt").is_file());
        remove_worktree(&repo, &wt_squash, true, Some("feat/squash")).unwrap();

        // 3. Rebase while branch is checked out in linked worktree + diverged main!
        let wt_rebase = guard.0.join("wt_rebase");
        create_worktree(
            &repo,
            "feat/rebase",
            Some(&main_branch),
            Some(&wt_rebase),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        // Advance main
        fs::write(repo.join("main_ahead.txt"), "ahead\n").unwrap();
        stage_all(&repo).unwrap();
        commit(&repo, "chore: main advances").unwrap();
        // Advance feat/rebase
        fs::write(wt_rebase.join("rebased.txt"), "rebased\n").unwrap();
        stage_all(&wt_rebase).unwrap();
        commit(&wt_rebase, "feat: rebased commit").unwrap();

        let sha3 = merge_worktree_branch(
            &repo,
            "feat/rebase",
            &main_branch,
            MergeStrategy::Rebase,
            None,
        )
        .unwrap();
        assert!(!sha3.is_empty());
        assert!(repo.join("rebased.txt").is_file());
        assert!(repo.join("main_ahead.txt").is_file());
        remove_worktree(&repo, &wt_rebase, false, Some("feat/rebase")).unwrap();

        // 4. Rebase conflict aborts cleanly leaving worktree clean.
        let wt_conflict = guard.0.join("wt_conflict");
        create_worktree(
            &repo,
            "feat/conflict",
            Some(&main_branch),
            Some(&wt_conflict),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        fs::write(repo.join("main.txt"), "main conflict edit\n").unwrap();
        stage_all(&repo).unwrap();
        commit(&repo, "main conflict").unwrap();
        fs::write(wt_conflict.join("main.txt"), "wt conflict edit\n").unwrap();
        stage_all(&wt_conflict).unwrap();
        commit(&wt_conflict, "wt conflict").unwrap();

        let res = merge_worktree_branch(
            &repo,
            "feat/conflict",
            &main_branch,
            MergeStrategy::Rebase,
            None,
        );
        assert!(res.is_err());
        // Worktree should have aborted rebase cleanly.
        assert!(!wt_conflict.join(".git").join("rebase-merge").exists());
        ensure_clean_tracked(&wt_conflict, "conflict wt").unwrap();
        remove_worktree(&repo, &wt_conflict, true, Some("feat/conflict")).unwrap();
    }

    #[test]
    fn prunes_deleted_worktree_metadata() {
        let (guard, repo, main_branch) = make_temp_repo("prune");
        let wt_dest = guard.0.join("wt_gone");
        create_worktree(
            &repo,
            "feat/gone",
            Some(&main_branch),
            Some(&wt_dest),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        assert_eq!(list_worktrees(&repo).unwrap().len(), 2);

        // Simulate external directory deletion without git worktree remove.
        fs::remove_dir_all(&wt_dest).unwrap();
        let before_prune = list_worktrees(&repo).unwrap();
        assert!(before_prune.iter().any(|w| w.is_prunable));

        let _ = prune_worktrees(&repo).unwrap();
        let after_prune = list_worktrees(&repo).unwrap();
        assert_eq!(after_prune.len(), 1);
    }

    #[test]
    fn refuses_to_remove_main_repository_worktree() {
        let (_guard, repo, main_branch) = make_temp_repo("guard_main");
        assert!(remove_worktree(&repo, &repo, false, None).is_err());
        assert!(remove_worktree(&repo, &repo, true, Some(&main_branch)).is_err());
        assert!(repo.join(".git").exists());
        assert!(repo.join("main.txt").is_file());
    }

    #[test]
    fn creates_multi_repo_worktrees_and_rolls_back_atomically_on_failure() {
        let (_g1, repo1, branch1) = make_temp_repo("multi1");
        let (_g2, repo2, _branch2) = make_temp_repo("multi2");

        // 1. Success across both repos
        let set = create_multi_repo_worktrees(
            &[repo1.clone(), repo2.clone()],
            "feat/multi-sync",
            Some(&branch1),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        assert_eq!(set.entries.len(), 2);
        assert!(set.entries[0].worktree.path.is_dir());
        assert!(set.entries[1].worktree.path.is_dir());
        remove_multi_repo_worktrees(&set, true, true).unwrap();
        assert_eq!(list_worktrees(&repo1).unwrap().len(), 1);
        assert_eq!(list_worktrees(&repo2).unwrap().len(), 1);

        // 2. Failure on second (non-repo) rolls back first repo cleanly!
        let missing = repo2.join("does_not_exist_repo");
        let res = create_multi_repo_worktrees(
            &[repo1.clone(), missing],
            "feat/multi-rollback",
            Some(&branch1),
            &WorktreeSetupOptions::default(),
        );
        assert!(res.is_err());
        assert_eq!(list_worktrees(&repo1).unwrap().len(), 1);
    }

    #[test]
    fn sparse_checkout_and_worktree_cleanup_scanner_work_cleanly() {
        let (guard, repo, main_branch) = make_temp_repo("sparse_clean");
        fs::create_dir_all(repo.join("packages/web")).unwrap();
        fs::create_dir_all(repo.join("packages/mobile")).unwrap();
        fs::write(repo.join("packages/web/index.ts"), "export const a = 1;\n").unwrap();
        fs::write(repo.join("packages/mobile/app.ts"), "export const b = 2;\n").unwrap();
        stage_all(&repo).unwrap();
        commit(&repo, "chore: add monorepo packages").unwrap();

        let wt_dest = guard.0.join("wt_sparse");
        create_worktree(
            &repo,
            "feat/sparse-web",
            Some(&main_branch),
            Some(&wt_dest),
            &WorktreeSetupOptions::default(),
        )
        .unwrap();
        apply_sparse_checkout(&wt_dest, &["packages/web".to_string()]).unwrap();
        assert!(wt_dest.join("packages/web/index.ts").is_file());
        assert!(!wt_dest.join("packages/mobile/app.ts").exists());

        let candidates = scan_worktree_cleanup_candidates(&repo, Some(&main_branch)).unwrap();
        let wt_cand = candidates
            .iter()
            .find(|c| c.branch == "feat/sparse-web")
            .expect("sparse worktree candidate should be listed");
        assert!(!wt_cand.is_main);
        assert!(wt_cand.is_merged);
        assert!(wt_cand.size_bytes > 0);

        remove_worktree(&repo, &wt_dest, true, Some("feat/sparse-web")).unwrap();
    }

    #[test]
    fn linked_unignored_heavy_dir_is_excluded_locally_for_clean_removal() {
        let (guard, repo, main_branch) = make_temp_repo("exclude_linked");
        let heavy_marker = repo.join(".venv").join("pyvenv.cfg");
        fs::create_dir_all(heavy_marker.parent().unwrap()).unwrap();
        fs::write(&heavy_marker, "home = /usr/bin\n").unwrap();

        let wt_dest = guard.0.join("wt_excl");
        let setup = WorktreeSetupOptions {
            copy_env_files: false,
            junction_heavy_dirs: true,
            heavy_dir_names: vec![".venv".to_string()],
            custom_hook_cmd: None,
        };
        create_worktree(&repo, "feat/excl", Some(&main_branch), Some(&wt_dest), &setup).unwrap();
        assert!(wt_dest.join(".venv").join("pyvenv.cfg").is_file());

        // Even though `.gitignore` never listed `.venv`, `.git/info/exclude` hides the link so
        // `remove_worktree(..., force=false)` succeeds cleanly without touching the target.
        let status = run_git_stdout(&wt_dest, &["status", "--porcelain", "-uall"], true).unwrap();
        assert!(status.trim().is_empty(), "expected clean worktree status, got: {status}");
        remove_worktree(&repo, &wt_dest, false, Some("feat/excl")).unwrap();
        assert!(!wt_dest.exists());
        assert!(heavy_marker.is_file());
    }
}
