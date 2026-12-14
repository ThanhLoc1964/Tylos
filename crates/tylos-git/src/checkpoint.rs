//! Shadow-git turn checkpoints (`refs/tylos/checkpoints/<task_id>/<turn>`)
//! enabling instant 1-click Rewind without touching the user's real Git staging index.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
use crate::CREATE_NO_WINDOW;

static TEMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(1);

/// Metadata for a captured shadow-git working tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSnapshot {
    pub id: String,
    pub turn_index: u32,
    pub tree_sha: String,
    pub ref_name: String,
    pub label: String,
    pub created_at_unix: u64,
}

struct TempIndexGuard(PathBuf);

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let lock = PathBuf::from(format!("{}.lock", self.0.display()));
        let _ = std::fs::remove_file(lock);
    }
}

fn sanitize_ref_part(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn git_cmd(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Captures the entire working tree (tracked + untracked, respecting `.gitignore`) into
/// a Git tree object using a temporary `GIT_INDEX_FILE`, leaving the user's real index untouched.
pub fn create_checkpoint(
    repo_root: &Path,
    task_id: &str,
    turn_index: u32,
    label: &str,
) -> Result<CheckpointSnapshot> {
    let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_index = std::env::temp_dir().join(format!(
        "tylos_shadow_idx_{}_{}_{}",
        std::process::id(),
        turn_index,
        seq
    ));
    let _guard = TempIndexGuard(temp_index.clone());

    // Seed temporary index from HEAD if present (ignore failure on unborn repos).
    let _ = git_cmd(repo_root)
        .env("GIT_INDEX_FILE", &temp_index)
        .args(["read-tree", "HEAD"])
        .output();

    // Stage all working tree files into the shadow index.
    let add_out = git_cmd(repo_root)
        .env("GIT_INDEX_FILE", &temp_index)
        .args(["add", "-A"])
        .output()
        .context("failed to run shadow git add -A")?;
    if !add_out.status.success() {
        bail!(
            "shadow git add -A failed: {}",
            String::from_utf8_lossy(&add_out.stderr).trim()
        );
    }

    // Write tree object into the repository's ODB.
    let write_out = git_cmd(repo_root)
        .env("GIT_INDEX_FILE", &temp_index)
        .args(["write-tree"])
        .output()
        .context("failed to run git write-tree")?;
    if !write_out.status.success() {
        bail!(
            "git write-tree failed: {}",
            String::from_utf8_lossy(&write_out.stderr).trim()
        );
    }
    let tree_sha = String::from_utf8_lossy(&write_out.stdout)
        .trim()
        .to_string();
    if tree_sha.is_empty() {
        bail!("git write-tree returned an empty tree SHA");
    }

    let safe_task = sanitize_ref_part(task_id);
    let ref_name = format!("refs/tylos/checkpoints/{safe_task}/{turn_index:04}");
    let _ = git_cmd(repo_root)
        .args(["update-ref", &ref_name, &tree_sha])
        .output();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    Ok(CheckpointSnapshot {
        id: format!("cp-{safe_task}-{turn_index:04}"),
        turn_index,
        tree_sha,
        ref_name,
        label: label.to_string(),
        created_at_unix: now,
    })
}

/// Restores the working tree to a previously captured shadow-git tree SHA.
/// Uses `git read-tree --reset -u <tree_sha>` and cleans untracked files created afterwards,
/// while preserving ignored files (such as `node_modules` / `target` / `.env`).
pub fn restore_checkpoint(repo_root: &Path, tree_sha: &str) -> Result<()> {
    let clean_sha = tree_sha.trim();
    if clean_sha.is_empty()
        || !clean_sha
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    {
        bail!("invalid checkpoint tree SHA: '{tree_sha}'");
    }

    // Preserve the user's real staged index tree before temporarily resetting working tree.
    let saved_index_tree = git_cmd(repo_root)
        .args(["write-tree"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let out = git_cmd(repo_root)
        .args(["read-tree", "--reset", "-u", clean_sha])
        .output()
        .context("failed to execute git read-tree --reset -u")?;
    if !out.status.success() {
        bail!(
            "git read-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    // Remove newly added untracked (non-ignored) files not present in the snapshot.
    let clean_out = git_cmd(repo_root)
        .args(["clean", "-fd"])
        .output()
        .context("failed to execute git clean -fd")?;
    if !clean_out.status.success() {
        bail!(
            "git clean -fd failed: {}",
            String::from_utf8_lossy(&clean_out.stderr).trim()
        );
    }

    // Restore the user's real staged index without touching the restored working tree;
    // fall back to mixed reset to HEAD only on unborn repos.
    if let Some(prev_idx_tree) = saved_index_tree {
        let _ = git_cmd(repo_root)
            .args(["read-tree", &prev_idx_tree])
            .output();
    } else {
        let _ = git_cmd(repo_root).args(["reset", "--mixed", "HEAD"]).output();
    }

    Ok(())
}

/// Lists all recorded checkpoint refs for a given task id.
pub fn list_checkpoints(repo_root: &Path, task_id: &str) -> Result<Vec<(String, String)>> {
    let prefix = format!("refs/tylos/checkpoints/{}/", sanitize_ref_part(task_id));
    let out = git_cmd(repo_root)
        .args(["for-each-ref", "--format=%(refname) %(objectname)", &prefix])
        .output()
        .context("failed to list checkpoint refs")?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((ref_name, sha)) = line.split_once(' ') {
            results.push((ref_name.to_string(), sha.trim().to_string()));
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn run_git(cwd: &Path, args: &[&str]) {
        let out = git_cmd(cwd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn shadow_checkpoint_captures_and_restores_without_touching_index() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let repo = std::env::temp_dir().join(format!(
            "tylos_cp_test_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@tylos.dev"]);
        run_git(&repo, &["config", "user.name", "Tylos"]);
        fs::write(repo.join("app.rs"), "fn v1() {}\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        // Make an unstaged change + an untracked file, then capture checkpoint 1.
        fs::write(repo.join("app.rs"), "fn v2() {}\n").unwrap();
        fs::write(repo.join("notes.txt"), "keep me\n").unwrap();

        let cp = create_checkpoint(&repo, "task-demo", 1, "Before edit").unwrap();
        assert!(!cp.tree_sha.is_empty());

        // Real index must still have zero staged files!
        let staged = git_cmd(&repo)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&staged.stdout).trim().is_empty());

        // Mutate app.rs and add a bad extra file.
        fs::write(repo.join("app.rs"), "fn broken() {}\n").unwrap();
        fs::write(repo.join("extra_bad.rs"), "trash\n").unwrap();

        restore_checkpoint(&repo, &cp.tree_sha).unwrap();

        assert_eq!(
            fs::read_to_string(repo.join("app.rs"))
                .unwrap()
                .replace("\r\n", "\n"),
            "fn v2() {}\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("notes.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "keep me\n"
        );
        assert!(!repo.join("extra_bad.rs").exists());

        let refs = list_checkpoints(&repo, "task-demo").unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].1, cp.tree_sha);

        let _ = fs::remove_dir_all(repo);
    }
}
