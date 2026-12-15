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

/// Structured PR check entry with optional failed GitHub Actions log excerpt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckEntry {
    pub name: String,
    pub state: String,
    pub bucket: String,
    pub workflow: String,
    pub link: String,
    pub run_id: Option<String>,
    pub failed_log_excerpt: Option<String>,
}

/// Detailed PR checks report including extracted failing CI logs (up to 5 failing runs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PrChecksReport {
    pub checks: Vec<PrCheckEntry>,
    pub passing_count: usize,
    pub failing_count: usize,
    pub pending_count: usize,
    pub raw_summary: String,
}

impl PrChecksReport {
    /// Formats failing CI checks + log excerpts into a focused agent prompt.
    pub fn format_failure_prompt(&self) -> String {
        let mut out = String::from(
            "Fix the failing PR CI checks below. Inspect the error excerpts, apply minimal fixes, and verify locally:\n",
        );
        for chk in self.checks.iter().filter(|c| c.bucket == "fail") {
            out.push_str(&format!("\n### Failed Check: {} ({})\n", chk.name, chk.state));
            if !chk.link.is_empty() {
                out.push_str(&format!("Link: {}\n", chk.link));
            }
            if let Some(ref excerpt) = chk.failed_log_excerpt
                && !excerpt.trim().is_empty()
            {
                out.push_str("```text\n");
                out.push_str(excerpt.trim());
                out.push_str("\n```\n");
            }
        }
        out
    }
}

fn extract_actions_run_id(link: &str) -> Option<String> {
    let idx = link.find("/actions/runs/")?;
    let rest = &link[idx + "/actions/runs/".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { None } else { Some(digits) }
}

fn tail_log_excerpt(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let skip = count.saturating_sub(max_chars);
    let tail: String = trimmed.chars().skip(skip).collect();
    format!("...[earlier log lines omitted]...\n{tail}")
}

/// Queries structured PR check statuses and extracts failed CI job log excerpts (up to 5 runs).
pub fn inspect_pr_checks_detailed(worktree_path: &Path) -> Result<PrChecksReport> {
    if !is_gh_cli_available() {
        bail!("GitHub CLI (`gh`) is not installed or not found on PATH");
    }
    let out = run_cmd(
        worktree_path,
        "gh",
        &["pr", "checks", "--json", "name,state,bucket,link,workflow"],
    )?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&stdout) else {
        let raw = format!("{stdout}\n{stderr}").trim().to_string();
        return Ok(PrChecksReport {
            raw_summary: raw,
            ..Default::default()
        });
    };
    let Some(arr) = val.as_array() else {
        return Ok(PrChecksReport::default());
    };

    let mut report = PrChecksReport::default();
    let mut fetched_logs = 0usize;
    let mut summary_lines = Vec::new();
    for item in arr {
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("check")
            .to_string();
        let state = item
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let bucket = item
            .get("bucket")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let workflow = item
            .get("workflow")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let link = item
            .get("link")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let run_id = extract_actions_run_id(&link);

        match bucket.as_str() {
            "pass" | "skipping" => report.passing_count += 1,
            "fail" | "cancel" => report.failing_count += 1,
            _ => report.pending_count += 1,
        }

        let mut failed_log_excerpt = None;
        if bucket == "fail"
            && fetched_logs < 5
            && let Some(ref rid) = run_id
            && let Ok(log_out) = run_cmd(worktree_path, "gh", &["run", "view", rid, "--log-failed"])
        {
            let log_txt = String::from_utf8_lossy(&log_out.stdout);
            if !log_txt.trim().is_empty() {
                failed_log_excerpt = Some(tail_log_excerpt(&log_txt, 3_500));
                fetched_logs += 1;
            }
        }
        summary_lines.push(format!("[{}] {}", bucket.to_uppercase(), name));
        report.checks.push(PrCheckEntry {
            name,
            state,
            bucket,
            workflow,
            link,
            run_id,
            failed_log_excerpt,
        });
    }
    report.raw_summary = summary_lines.join("\n");
    Ok(report)
}

/// Lightweight GitHub issue descriptor fetched via `gh issue list` for 1-click task/worktree creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubIssueItem {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub url: String,
    pub labels: Vec<String>,
    pub body_preview: String,
}

/// Lists open GitHub issues for `repo_root` via `gh issue list`.
pub fn list_github_issues(repo_root: &Path, limit: usize) -> Result<Vec<GithubIssueItem>> {
    if !is_gh_cli_available() {
        bail!("GitHub CLI (`gh`) is not installed or not found on PATH");
    }
    let lim = limit.clamp(1, 50).to_string();
    let out = run_cmd(
        repo_root,
        "gh",
        &[
            "issue",
            "list",
            "--state",
            "open",
            "--limit",
            &lim,
            "--json",
            "number,title,state,url,labels,body",
        ],
    )?;
    if !out.status.success() {
        bail!(
            "gh issue list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let val: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_default();
    let mut issues = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            let number = item.get("number").and_then(|v| v.as_u64()).unwrap_or(0);
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if number == 0 || title.is_empty() {
                continue;
            }
            let state = item
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("OPEN")
                .to_string();
            let url = item
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let labels = item
                .get("labels")
                .and_then(|v| v.as_array())
                .map(|la| {
                    la.iter()
                        .filter_map(|l| l.get("name").and_then(|n| n.as_str()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let body_preview: String = item
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .chars()
                .take(400)
                .collect();
            issues.push(GithubIssueItem {
                number,
                title,
                state,
                url,
                labels,
                body_preview,
            });
        }
    }
    Ok(issues)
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
        assert_eq!(
            extract_actions_run_id("https://github.com/org/repo/actions/runs/123456789/job/99"),
            Some("123456789".to_string())
        );
    }
}
