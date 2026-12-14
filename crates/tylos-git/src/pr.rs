//! GitHub PR creation, branch upstream push, and CI checks inspection via `git` + `gh` CLI.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
use crate::CREATE_NO_WINDOW;

/// Options for creating a pull request from an agent worktree branch.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrCreateOptions {
    pub title: String,
    pub body: String,
    pub base_branch: Option<String>,
    pub draft: bool,
}

/// Result returned after creating or inspecting a GitHub Pull Request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrInfo {
    pub url: String,
    pub branch: String,
    pub base_branch: Option<String>,
    pub checks_summary: Option<String>,
}

fn run_cmd(cwd: &Path, program: &str, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd).args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output()
        .with_context(|| format!("failed to spawn `{program}`"))
}

/// Returns `true` if the GitHub CLI (`gh`) is available on `PATH`.
pub fn is_gh_cli_available() -> bool {
    let mut cmd = Command::new("gh");
    cmd.arg("--version");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output().is_ok_and(|o| o.status.success())
}

/// Pushes `branch` to `origin` with upstream tracking (`git push -u origin <branch>`).
pub fn push_branch_upstream(worktree_path: &Path, branch: &str) -> Result<String> {
    let out = run_cmd(worktree_path, "git", &["push", "-u", "origin", branch])?;
    if !out.status.success() {
        bail!(
            "git push failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Pushes the worktree branch and opens a Pull Request via `gh pr create`.
pub fn push_and_create_pr(
    worktree_path: &Path,
    branch: &str,
    opts: &PrCreateOptions,
) -> Result<PrInfo> {
    if !is_gh_cli_available() {
        bail!("GitHub CLI (`gh`) is not installed or not found on PATH");
    }
    push_branch_upstream(worktree_path, branch)?;

    let title = if opts.title.trim().is_empty() {
        format!("agent: {branch}")
    } else {
        opts.title.trim().to_string()
    };
    let mut args = vec![
        "pr".to_string(),
        "create".to_string(),
        "--title".to_string(),
        title,
        "--body".to_string(),
        opts.body.clone(),
    ];
    if let Some(base) = opts
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push("--base".to_string());
        args.push(base.to_string());
    }
    if opts.draft {
        args.push("--draft".to_string());
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_cmd(worktree_path, "gh", &arg_refs)?;
    if !out.status.success() {
        bail!(
            "gh pr create failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let url = stdout
        .lines()
        .rev()
        .find(|l| l.starts_with("http://") || l.starts_with("https://"))
        .unwrap_or(stdout.trim())
        .to_string();

    Ok(PrInfo {
        url,
        branch: branch.to_string(),
        base_branch: opts.base_branch.clone(),
        checks_summary: None,
    })
}

/// Queries CI check status for the current branch's PR via `gh pr checks`.
pub fn inspect_pr_checks(worktree_path: &Path) -> Result<String> {
    if !is_gh_cli_available() {
        bail!("GitHub CLI (`gh`) is not installed or not found on PATH");
    }
    let out = run_cmd(worktree_path, "gh", &["pr", "checks"])?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(combined.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_options_default_cleanly() {
        let opts = PrCreateOptions {
            title: "feat: add checkpoints".to_string(),
            body: "Automated PR".to_string(),
            base_branch: Some("main".to_string()),
            draft: true,
        };
        assert_eq!(opts.title, "feat: add checkpoints");
        assert!(opts.draft);
    }
}
