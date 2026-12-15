//! Native GitLab (cloud & self-hosted) + GitHub Actions CI/CD Pipelines & Merge Request / PR engine.
//!
//! Automatically detects the Git hosting forge from `git remote get-url origin`, resolves
//! authentication cleanly (Tylos DPAPI-encrypted token -> env vars -> `glab` / `gh` CLI),
//! fetches active Merge Requests / Pull Requests, recent pipelines, stage/job graphs, live
//! ANSI-cleaned job logs, and executes retry / cancel / play actions natively over HTTP.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tylos_workspace::{GitForgeKind, TylosSettings};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
use crate::CREATE_NO_WINDOW;

/// Parsed Git remote forge target (`GitLab` cloud/self-hosted or `GitHub`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitForgeRemote {
    pub kind: GitForgeKind,
    /// Scheme (`https` or `http`).
    pub scheme: String,
    /// Hostname (and optional HTTP port if non-standard).
    pub host: String,
    /// Full project path without `.git` (e.g. `vau-edu/vaa-ql-vanbang` or `org/sub/repo`).
    pub project_path: String,
    /// Original remote URL string.
    pub raw_url: String,
}

impl GitForgeRemote {
    pub fn base_url(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }

    pub fn project_web_url(&self) -> String {
        format!("{}/{}", self.base_url(), self.project_path)
    }

    pub fn pipelines_web_url(&self) -> String {
        match self.kind {
            GitForgeKind::GitLab => format!("{}/-/pipelines", self.project_web_url()),
            GitForgeKind::GitHub => format!("{}/actions", self.project_web_url()),
        }
    }

    /// Direct URL to create a Personal Access Token with prefilled name & minimal scopes.
    pub fn token_setup_url(&self) -> String {
        match self.kind {
            GitForgeKind::GitLab => format!(
                "{}/-/user_settings/personal_access_tokens?name=Tylos+IDE&scopes=api,read_api",
                self.base_url()
            ),
            GitForgeKind::GitHub => format!(
                "{}/settings/tokens/new?description=Tylos+IDE&scopes=repo,workflow",
                self.base_url()
            ),
        }
    }

    /// URL-encoded GitLab project path (`group/sub/repo` -> `group%2Fsub%2Frepo`).
    pub fn gitlab_encoded_project(&self) -> String {
        self.project_path
            .bytes()
            .flat_map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    vec![b as char]
                }
                _ => format!("%{:02X}", b).chars().collect(),
            })
            .collect()
    }
}

/// Unified CI/CD pipeline & job status across GitLab CI and GitHub Actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PipelineStatus {
    Running,
    Pending,
    Passed,
    Warning,
    Failed,
    Canceled,
    Skipped,
    Manual,
    #[default]
    Other,
}

impl PipelineStatus {
    pub fn from_forge_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" | "in_progress" | "preparing" => Self::Running,
            "pending" | "created" | "queued" | "waiting" | "waiting_for_resource"
            | "requested" | "scheduled" => Self::Pending,
            "success" | "passed" | "completed" => Self::Passed,
            "success-with-warnings" | "passed_with_warnings" | "warning" => Self::Warning,
            "failed" | "failure" | "timed_out" | "startup_failure" | "action_required" => {
                Self::Failed
            }
            "canceled" | "cancelled" => Self::Canceled,
            "skipped" | "neutral" => Self::Skipped,
            "manual" => Self::Manual,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Pending => "Pending",
            Self::Passed => "Passed",
            Self::Warning => "Warning",
            Self::Failed => "Failed",
            Self::Canceled => "Canceled",
            Self::Skipped => "Skipped",
            Self::Manual => "Manual",
            Self::Other => "Unknown",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Pending)
    }

    pub fn is_failed(self) -> bool {
        matches!(self, Self::Failed)
    }

    pub fn is_warning(self) -> bool {
        matches!(self, Self::Warning)
    }

    pub fn is_passed(self) -> bool {
        matches!(self, Self::Passed | Self::Warning)
    }
}

/// Active Merge Request (GitLab) or Pull Request (GitHub) descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRequestSummary {
    pub iid: u64,
    pub title: String,
    pub state: String,
    pub source_branch: String,
    pub target_branch: String,
    pub author: String,
    pub web_url: String,
    pub auto_merge: bool,
    pub draft: bool,
    pub merge_status: String,
    pub head_pipeline_id: Option<u64>,
    pub head_pipeline_status: Option<PipelineStatus>,
}

/// Single job inside a CI pipeline stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineJob {
    pub id: u64,
    pub name: String,
    pub stage: String,
    pub status: PipelineStatus,
    pub duration_secs: Option<u64>,
    pub web_url: String,
    pub allow_failure: bool,
    pub runner_name: Option<String>,
    pub can_retry: bool,
    pub can_play: bool,
    pub can_cancel: bool,
}

/// Visual stage column containing one or more jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineStage {
    pub name: String,
    pub jobs: Vec<PipelineJob>,
}

impl PipelineStage {
    pub fn aggregate_status(&self) -> PipelineStatus {
        if self.jobs.iter().any(|j| j.status == PipelineStatus::Running) {
            PipelineStatus::Running
        } else if self.jobs.iter().any(|j| j.status == PipelineStatus::Pending) {
            PipelineStatus::Pending
        } else if self
            .jobs
            .iter()
            .any(|j| j.status == PipelineStatus::Failed && !j.allow_failure)
        {
            PipelineStatus::Failed
        } else if self
            .jobs
            .iter()
            .any(|j| j.status == PipelineStatus::Warning || (j.status == PipelineStatus::Failed && j.allow_failure))
        {
            PipelineStatus::Warning
        } else if self.jobs.iter().any(|j| j.status == PipelineStatus::Manual) {
            PipelineStatus::Manual
        } else if self.jobs.iter().any(|j| j.status == PipelineStatus::Passed) {
            PipelineStatus::Passed
        } else if self.jobs.iter().any(|j| j.status == PipelineStatus::Canceled) {
            PipelineStatus::Canceled
        } else if self.jobs.iter().any(|j| j.status == PipelineStatus::Skipped) {
            PipelineStatus::Skipped
        } else {
            PipelineStatus::Other
        }
    }
}

/// Single CI/CD pipeline execution (GitLab Pipeline or GitHub Workflow Run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineRun {
    pub id: u64,
    pub iid: Option<u64>,
    pub status: PipelineStatus,
    pub git_ref: String,
    pub sha: String,
    pub short_sha: String,
    pub source: String,
    pub commit_title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub duration_secs: Option<u64>,
    pub web_url: String,
    pub stages: Vec<PipelineStage>,
}

impl PipelineRun {
    pub fn display_number(&self) -> String {
        format!("#{}", self.id)
    }

    /// Formats ugly GitLab MR refs (`refs/merge-requests/103/head`) into clean `!103` badges.
    pub fn display_ref_label(&self) -> String {
        if let Some(rest) = self.git_ref.strip_prefix("refs/merge-requests/")
            && let Some(iid) = rest.split('/').next()
            && !iid.is_empty()
        {
            return format!("MR !{iid}");
        }
        self.git_ref.clone()
    }

    pub fn is_merge_request_pipeline(&self) -> bool {
        self.source == "merge_request_event" || self.git_ref.starts_with("refs/merge-requests/")
    }

    pub fn failed_jobs(&self) -> Vec<&PipelineJob> {
        self.stages
            .iter()
            .flat_map(|s| s.jobs.iter())
            .filter(|j| j.status.is_failed())
            .collect()
    }

    pub fn manual_jobs(&self) -> Vec<&PipelineJob> {
        self.stages
            .iter()
            .flat_map(|s| s.jobs.iter())
            .filter(|j| j.can_play || j.status == PipelineStatus::Manual)
            .collect()
    }

    /// Reconciles GitLab's `status: "success"` with allowed-failure jobs -> `PipelineStatus::Warning`.
    pub fn reconcile_warning_status(&mut self) {
        if self.status == PipelineStatus::Passed
            && self
                .stages
                .iter()
                .flat_map(|s| s.jobs.iter())
                .any(|j| j.status == PipelineStatus::Warning || (j.status == PipelineStatus::Failed && j.allow_failure))
        {
            self.status = PipelineStatus::Warning;
        }
    }
}

/// Complete CI/CD snapshot for one local Git repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgePipelinesSnapshot {
    pub remote: GitForgeRemote,
    pub current_branch: String,
    pub auth_source: Option<String>,
    pub needs_auth: bool,
    pub auth_hint: Option<String>,
    pub merge_requests: Vec<MergeRequestSummary>,
    pub pipelines: Vec<PipelineRun>,
}

impl ForgePipelinesSnapshot {
    /// Returns the newest pipeline (matching GitLab/GitHub Web top row).
    pub fn primary_pipeline(&self) -> Option<&PipelineRun> {
        self.pipelines.first()
    }

    /// Returns the active open MR/PR for the current branch, if any.
    pub fn current_branch_mr(&self) -> Option<&MergeRequestSummary> {
        self.merge_requests
            .iter()
            .find(|mr| mr.source_branch == self.current_branch)
            .or_else(|| self.merge_requests.first())
    }
}

/// Control action executed on a pipeline or individual job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineAction {
    RunNewPipeline(String),
    RetryPipeline(u64),
    CancelPipeline(u64),
    RetryJob(u64),
    PlayJob(u64),
    CancelJob(u64),
}

fn run_git_hidden(repo_root: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root).args(args);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// Parses an SSH, SCP-like, HTTP, or HTTPS Git remote URL into a [`GitForgeRemote`].
pub fn parse_git_remote_url(raw_url: &str) -> Result<GitForgeRemote> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        bail!("Git remote URL is empty");
    }

    let (scheme, host, path) = if trimmed.starts_with("http://") || trimmed.starts_with("https://")
    {
        let parsed = url::Url::parse(trimmed)
            .with_context(|| format!("Invalid HTTP(S) remote URL '{trimmed}'"))?;
        let scheme = parsed.scheme().to_string();
        let host_base = parsed
            .host_str()
            .context("Remote URL missing host")?
            .to_ascii_lowercase();
        let host = match parsed.port() {
            Some(p) if !((scheme == "https" && p == 443) || (scheme == "http" && p == 80)) => {
                format!("{host_base}:{p}")
            }
            _ => host_base,
        };
        let path = parsed
            .path()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string();
        (scheme, host, path)
    } else if trimmed.starts_with("ssh://") {
        let parsed = url::Url::parse(trimmed)
            .with_context(|| format!("Invalid SSH remote URL '{trimmed}'"))?;
        // SSH port (e.g. :2222) is not the HTTPS web API port, so keep only hostname.
        let host = parsed
            .host_str()
            .context("SSH remote URL missing host")?
            .to_ascii_lowercase();
        let path = parsed
            .path()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string();
        ("https".to_string(), host, path)
    } else if let Some((left, right)) = trimmed.split_once(':') {
        // SCP-like SSH syntax: `git@gitlab.vaa.edu.vn:vau-edu/vaa-ql-vanbang.git`
        let host = left
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(left)
            .trim()
            .to_ascii_lowercase();
        let path = right
            .trim()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string();
        ("https".to_string(), host, path)
    } else {
        bail!("Unsupported Git remote URL format: '{trimmed}'");
    };

    if host.is_empty() || path.is_empty() || !path.contains('/') {
        bail!("Could not extract host and project path from remote '{trimmed}'");
    }

    let kind = if host == "github.com" || host.contains("github.") || host.ends_with(".github.com")
    {
        GitForgeKind::GitHub
    } else {
        GitForgeKind::GitLab
    };

    Ok(GitForgeRemote {
        kind,
        scheme,
        host,
        project_path: path,
        raw_url: trimmed.to_string(),
    })
}

/// Detects the primary Git hosting forge (`GitLab` or `GitHub`) for `repo_root`.
pub fn detect_git_forge_remote(repo_root: &Path) -> Result<GitForgeRemote> {
    let url = run_git_hidden(repo_root, &["remote", "get-url", "origin"])
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let first_remote = run_git_hidden(repo_root, &["remote"])?
                .lines()
                .next()?
                .trim()
                .to_string();
            if first_remote.is_empty() {
                None
            } else {
                run_git_hidden(repo_root, &["remote", "get-url", &first_remote])
            }
        })
        .context("No Git remote (`origin`) configured for this repository")?;
    parse_git_remote_url(&url)
}

fn read_glab_cli_token(host: &str) -> Option<String> {
    let candidates = [
        dirs::config_dir().map(|d| d.join("glab-cli").join("config.yml")),
        dirs::home_dir().map(|d| d.join(".config").join("glab-cli").join("config.yml")),
    ];
    let target_host = host.trim().to_ascii_lowercase();
    for path in candidates.into_iter().flatten() {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut in_host_section = false;
        let mut host_indent = 0usize;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            if in_host_section && indent <= host_indent {
                in_host_section = false;
            }
            if !in_host_section {
                let key = trimmed.trim_end_matches(':').trim_matches('"').trim_matches('\'');
                if key.eq_ignore_ascii_case(&target_host) {
                    in_host_section = true;
                    host_indent = indent;
                }
            } else if let Some(val) = trimmed.strip_prefix("token:") {
                let tok = val.trim().trim_matches('"').trim_matches('\'').to_string();
                if !tok.is_empty() {
                    return Some(tok);
                }
            }
        }
    }
    None
}

fn read_gh_cli_token(host: &str) -> Option<String> {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token", "--hostname", host]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if out.status.success() {
        let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

/// Resolves `(token, source_label, use_http_override)` for `remote`.
pub fn resolve_forge_token(
    remote: &GitForgeRemote,
    settings: &TylosSettings,
) -> Option<(String, String, bool)> {
    if let Some((tok, insecure_http)) = settings.git_forge_token_for_host(&remote.host) {
        return Some((tok, "Tylos Token".to_string(), insecure_http));
    }
    match remote.kind {
        GitForgeKind::GitLab => {
            for env_key in ["GITLAB_TOKEN", "GITLAB_PRIVATE_TOKEN", "GL_TOKEN"] {
                if let Ok(v) = std::env::var(env_key)
                    && !v.trim().is_empty()
                {
                    return Some((v.trim().to_string(), format!("Env ({env_key})"), false));
                }
            }
            if let Some(tok) = read_glab_cli_token(&remote.host) {
                return Some((tok, "glab CLI".to_string(), false));
            }
        }
        GitForgeKind::GitHub => {
            for env_key in ["GH_TOKEN", "GITHUB_TOKEN"] {
                if let Ok(v) = std::env::var(env_key)
                    && !v.trim().is_empty()
                {
                    return Some((v.trim().to_string(), format!("Env ({env_key})"), false));
                }
            }
            if let Some(tok) = read_gh_cli_token(&remote.host) {
                return Some((tok, "gh CLI".to_string(), false));
            }
        }
    }
    None
}

/// Strips ANSI CSI/OSC escape codes and GitLab collapsible section markers from CI job logs.
pub fn strip_ansi_escape_codes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                continue;
            }
            out.push('\n');
            continue;
        }
        out.push(ch);
    }

    // Remove GitLab internal `section_start:1700000:name` / `section_end:...` noise lines.
    out.lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("section_start:") || t.starts_with("section_end:"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Groups flat jobs into ordered [`PipelineStage`] columns preserving first-seen stage order.
pub fn group_jobs_into_stages(jobs: Vec<PipelineJob>) -> Vec<PipelineStage> {
    let mut order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Vec<PipelineJob>> = HashMap::new();
    for job in jobs {
        if !buckets.contains_key(&job.stage) {
            order.push(job.stage.clone());
        }
        buckets.entry(job.stage.clone()).or_default().push(job);
    }
    order
        .into_iter()
        .map(|name| PipelineStage {
            jobs: buckets.remove(&name).unwrap_or_default(),
            name,
        })
        .collect()
}

/// Formats a failed CI job + cleaned log tail into a concise, actionable prompt for the AI Agent.
pub fn format_failed_job_prompt(
    remote: &GitForgeRemote,
    pipeline: &PipelineRun,
    job: &PipelineJob,
    raw_log: &str,
) -> String {
    let clean = strip_ansi_escape_codes(raw_log);
    let max_chars = 6_000usize;
    let total_chars = clean.chars().count();
    let excerpt = if total_chars > max_chars {
        let tail: String = clean.chars().skip(total_chars - max_chars).collect();
        format!("...[earlier log lines omitted]...\n{tail}")
    } else {
        clean
    };
    format!(
        "Fix the failing {} CI job below, verify locally, and summarize the root cause:\n\n\
         - Project: `{}` (`{}`)\n\
         - Pipeline: {} on branch `{}` (commit `{}`)\n\
         - Failed Job: `{}` in stage `{}`\n\
         - Job URL: {}\n\n\
         ### Job Log Excerpt\n\
         ```text\n{}\n```",
        remote.kind.label(),
        remote.project_path,
        remote.host,
        pipeline.display_number(),
        pipeline.git_ref,
        pipeline.short_sha,
        job.name,
        job.stage,
        job.web_url,
        excerpt.trim()
    )
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent("Tylos-IDE/0.1")
        .build()
        .context("Failed to initialize HTTP client for CI/CD API")
}

fn run_async_blocking<F, T>(fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(fut))
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("Failed to create async runtime for CI/CD API")?;
        rt.block_on(fut)
    }
}

/// Fetches active Merge Requests / Pull Requests and recent pipelines, enriching the top 8
/// pipelines (plus `selected_pipeline_id` if provided) concurrently with stages, jobs, commit titles,
/// durations, and `Warning` (`allow_failure`) statuses.
pub fn fetch_forge_pipelines(
    repo_root: &Path,
    settings: &TylosSettings,
    selected_pipeline_id: Option<u64>,
) -> Result<ForgePipelinesSnapshot> {
    let mut remote = detect_git_forge_remote(repo_root)?;
    let current_branch = run_git_hidden(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "HEAD".to_string());

    let resolved = resolve_forge_token(&remote, settings);
    if let Some((_, _, true)) = resolved {
        remote.scheme = "http".to_string();
    }
    let (token, auth_source) = match resolved {
        Some((t, src, _)) => (Some(t), Some(src)),
        None => (None, None),
    };

    run_async_blocking(async move {
        match remote.kind {
            GitForgeKind::GitLab => {
                fetch_gitlab_snapshot(
                    remote,
                    current_branch,
                    token,
                    auth_source,
                    selected_pipeline_id,
                )
                .await
            }
            GitForgeKind::GitHub => {
                fetch_github_snapshot(
                    remote,
                    current_branch,
                    token,
                    auth_source,
                    selected_pipeline_id,
                )
                .await
            }
        }
    })
}

/// Fetches stages & jobs for a specific pipeline ID on demand.
pub fn fetch_pipeline_stages(
    remote: &GitForgeRemote,
    pipeline_id: u64,
    settings: &TylosSettings,
) -> Result<Vec<PipelineStage>> {
    let mut remote = remote.clone();
    let resolved = resolve_forge_token(&remote, settings);
    if let Some((_, _, true)) = resolved {
        remote.scheme = "http".to_string();
    }
    let token = resolved.map(|(t, _, _)| t);

    run_async_blocking(async move {
        let client = build_http_client()?;
        match remote.kind {
            GitForgeKind::GitLab => {
                fetch_gitlab_pipeline_stages(&client, &remote, pipeline_id, token.as_deref()).await
            }
            GitForgeKind::GitHub => {
                fetch_github_run_stages(&client, &remote, pipeline_id, token.as_deref()).await
            }
        }
    })
}

/// Fetches ANSI-cleaned live trace log text for one CI job.
pub fn fetch_pipeline_job_log(
    remote: &GitForgeRemote,
    job_id: u64,
    settings: &TylosSettings,
) -> Result<String> {
    let mut remote = remote.clone();
    let resolved = resolve_forge_token(&remote, settings);
    if let Some((_, _, true)) = resolved {
        remote.scheme = "http".to_string();
    }
    let token = resolved.map(|(t, _, _)| t);

    run_async_blocking(async move {
        let client = build_http_client()?;
        match remote.kind {
            GitForgeKind::GitLab => {
                let url = format!(
                    "{}/api/v4/projects/{}/jobs/{}/trace",
                    remote.base_url(),
                    remote.gitlab_encoded_project(),
                    job_id
                );
                let mut req = client.get(&url);
                if let Some(ref t) = token {
                    req = req.header("PRIVATE-TOKEN", t);
                }
                let resp = req.send().await.context("Failed to fetch GitLab job trace")?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    bail!("GitLab trace API returned HTTP {status}: {}", body.trim());
                }
                Ok(strip_ansi_escape_codes(&body))
            }
            GitForgeKind::GitHub => {
                let api_base = github_api_base(&remote);
                let url = format!(
                    "{api_base}/repos/{}/actions/jobs/{job_id}/logs",
                    remote.project_path
                );
                let mut req = client
                    .get(&url)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28");
                if let Some(ref t) = token {
                    req = req.bearer_auth(t);
                }
                let resp = req.send().await.context("Failed to fetch GitHub job log")?;
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    bail!("GitHub job logs API returned HTTP {status}: {}", body.trim());
                }
                Ok(strip_ansi_escape_codes(&body))
            }
        }
    })
}

/// Executes a 1-click Retry / Cancel / Play action on a pipeline or job.
pub fn trigger_pipeline_action(
    remote: &GitForgeRemote,
    action: PipelineAction,
    settings: &TylosSettings,
) -> Result<String> {
    let mut remote = remote.clone();
    let resolved = resolve_forge_token(&remote, settings);
    if let Some((_, _, true)) = resolved {
        remote.scheme = "http".to_string();
    }
    let Some((token, _, _)) = resolved else {
        bail!(
            "A {} Personal Access Token with write/api scope is required to control pipelines",
            remote.kind.label()
        );
    };

    run_async_blocking(async move {
        let client = build_http_client()?;
        match remote.kind {
            GitForgeKind::GitLab => {
                let enc = remote.gitlab_encoded_project();
                let (endpoint, body_json, label) = match action {
                    PipelineAction::RunNewPipeline(ref_name) => (
                        format!("{}/api/v4/projects/{enc}/pipeline", remote.base_url()),
                        Some(serde_json::json!({ "ref": ref_name })),
                        format!("Started new pipeline on `{ref_name}`"),
                    ),
                    PipelineAction::RetryPipeline(id) => (
                        format!("{}/api/v4/projects/{enc}/pipelines/{id}/retry", remote.base_url()),
                        None,
                        format!("Retried pipeline #{id}"),
                    ),
                    PipelineAction::CancelPipeline(id) => (
                        format!("{}/api/v4/projects/{enc}/pipelines/{id}/cancel", remote.base_url()),
                        None,
                        format!("Canceled pipeline #{id}"),
                    ),
                    PipelineAction::RetryJob(id) => (
                        format!("{}/api/v4/projects/{enc}/jobs/{id}/retry", remote.base_url()),
                        None,
                        format!("Retried job #{id}"),
                    ),
                    PipelineAction::PlayJob(id) => (
                        format!("{}/api/v4/projects/{enc}/jobs/{id}/play", remote.base_url()),
                        None,
                        format!("Triggered deploy / manual job #{id}"),
                    ),
                    PipelineAction::CancelJob(id) => (
                        format!("{}/api/v4/projects/{enc}/jobs/{id}/cancel", remote.base_url()),
                        None,
                        format!("Canceled job #{id}"),
                    ),
                };
                let mut req = client.post(&endpoint).header("PRIVATE-TOKEN", &token);
                if let Some(json_body) = body_json {
                    req = req.json(&json_body);
                }
                let resp = req
                    .send()
                    .await
                    .context("Failed to send GitLab pipeline action")?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    bail!("GitLab action failed (HTTP {status}): {}", body.trim());
                }
                Ok(label)
            }
            GitForgeKind::GitHub => {
                let api_base = github_api_base(&remote);
                let (endpoint, label) = match action {
                    PipelineAction::RunNewPipeline(ref_name) => {
                        bail!(
                            "GitHub Actions requires selecting a specific workflow_dispatch file; open Actions on web to dispatch `{ref_name}`"
                        );
                    }
                    PipelineAction::RetryPipeline(id) => (
                        format!("{api_base}/repos/{}/actions/runs/{id}/rerun", remote.project_path),
                        format!("Re-ran workflow #{id}"),
                    ),
                    PipelineAction::CancelPipeline(id) | PipelineAction::CancelJob(id) => (
                        format!("{api_base}/repos/{}/actions/runs/{id}/cancel", remote.project_path),
                        format!("Canceled workflow #{id}"),
                    ),
                    PipelineAction::RetryJob(id) | PipelineAction::PlayJob(id) => (
                        format!("{api_base}/repos/{}/actions/jobs/{id}/rerun", remote.project_path),
                        format!("Re-ran job #{id}"),
                    ),
                };
                let resp = client
                    .post(&endpoint)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .bearer_auth(&token)
                    .send()
                    .await
                    .context("Failed to send GitHub Actions request")?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    bail!("GitHub action failed (HTTP {status}): {}", body.trim());
                }
                Ok(label)
            }
        }
    })
}

// =============================================================================
// GitLab REST API v4 Implementation
// =============================================================================

async fn fetch_gitlab_snapshot(
    remote: GitForgeRemote,
    current_branch: String,
    token: Option<String>,
    auth_source: Option<String>,
    selected_pipeline_id: Option<u64>,
) -> Result<ForgePipelinesSnapshot> {
    let client = build_http_client()?;
    let enc = remote.gitlab_encoded_project();
    let pipe_url = format!(
        "{}/api/v4/projects/{enc}/pipelines?per_page=15",
        remote.base_url()
    );
    let mut req = client.get(&pipe_url);
    if let Some(ref t) = token {
        req = req.header("PRIVATE-TOKEN", t);
    }

    let resp = req.send().await.with_context(|| {
        format!(
            "Could not reach GitLab server `{}` (check network / VPN or HTTP toggle)",
            remote.host
        )
    })?;
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 || status.as_u16() == 404 {
        let hint = if token.is_none() {
            format!(
                "Connect a GitLab Personal Access Token for `{}` to view private pipelines, live job logs, and merge requests.",
                remote.host
            )
        } else {
            format!(
                "GitLab rejected the token (HTTP {status}). Verify your Personal Access Token has `read_api` or `api` scope for `{}`.",
                remote.project_path
            )
        };
        return Ok(ForgePipelinesSnapshot {
            remote,
            current_branch,
            auth_source,
            needs_auth: true,
            auth_hint: Some(hint),
            merge_requests: Vec::new(),
            pipelines: Vec::new(),
        });
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("GitLab pipelines API returned HTTP {status}: {}", body.trim());
    }

    let raw_pipes: Vec<serde_json::Value> = resp.json().await.unwrap_or_default();
    let mut pipelines: Vec<PipelineRun> = raw_pipes
        .into_iter()
        .filter_map(|v| parse_gitlab_pipeline_item(&v))
        .collect();

    // Fetch open Merge Requests (non-fatal if disabled on project).
    let mr_url = format!(
        "{}/api/v4/projects/{enc}/merge_requests?state=opened&per_page=10&order_by=updated_at",
        remote.base_url()
    );
    let mut mr_req = client.get(&mr_url);
    if let Some(ref t) = token {
        mr_req = mr_req.header("PRIVATE-TOKEN", t);
    }
    let mut merge_requests = Vec::new();
    if let Ok(mr_resp) = mr_req.send().await
        && mr_resp.status().is_success()
        && let Ok(arr) = mr_resp.json::<Vec<serde_json::Value>>().await
    {
        for v in arr {
            if let Some(mr) = parse_gitlab_mr_item(&v) {
                merge_requests.push(mr);
            }
        }
    }
    // Prioritize MRs whose source_branch matches current_branch.
    merge_requests.sort_by_key(|mr| mr.source_branch != current_branch);

    // Enrich top 8 recent pipelines (plus `selected_pipeline_id` if outside top 8) concurrently
    // with full jobs+bridges, exact duration, Warning (`detailed_status`), and commit titles.
    let mut enrich_indices: Vec<usize> = (0..pipelines.len().min(8)).collect();
    if let Some(sel_id) = selected_pipeline_id
        && let Some(pos) = pipelines.iter().position(|p| p.id == sel_id)
        && !enrich_indices.contains(&pos)
    {
        enrich_indices.push(pos);
    }

    let enrich_futs = enrich_indices.iter().map(|&ix| {
        let pid = pipelines[ix].id;
        let client_ref = &client;
        let remote_ref = &remote;
        let enc_ref = &enc;
        let tok_ref = token.as_deref();
        async move {
            let stages_fut = fetch_gitlab_pipeline_stages(client_ref, remote_ref, pid, tok_ref);
            let detail_url = format!("{}/api/v4/projects/{enc_ref}/pipelines/{pid}", remote_ref.base_url());
            let detail_fut = async {
                let mut d_req = client_ref.get(&detail_url);
                if let Some(t) = tok_ref {
                    d_req = d_req.header("PRIVATE-TOKEN", t);
                }
                let d_resp = d_req.send().await.ok()?;
                if !d_resp.status().is_success() {
                    return None;
                }
                d_resp.json::<serde_json::Value>().await.ok()
            };
            let (stages_res, detail_opt) = futures_util::future::join(stages_fut, detail_fut).await;
            (ix, stages_res.ok(), detail_opt)
        }
    });

    // Fetch commit titles concurrently for unique SHAs of enriched pipelines.
    let mut unique_shas: Vec<String> = Vec::new();
    for &ix in &enrich_indices {
        let sha = &pipelines[ix].sha;
        if !sha.is_empty() && !unique_shas.contains(sha) {
            unique_shas.push(sha.clone());
        }
    }
    let commit_futs = unique_shas.iter().map(|sha| {
        let client_ref = &client;
        let remote_ref = &remote;
        let enc_ref = &enc;
        let tok_ref = token.as_deref();
        let sha_owned = sha.clone();
        async move {
            let url = format!(
                "{}/api/v4/projects/{enc_ref}/repository/commits/{sha_owned}",
                remote_ref.base_url()
            );
            let mut req = client_ref.get(&url);
            if let Some(t) = tok_ref {
                req = req.header("PRIVATE-TOKEN", t);
            }
            let resp = req.send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let v = resp.json::<serde_json::Value>().await.ok()?;
            let title = v.get("title")?.as_str()?.trim().to_string();
            Some((sha_owned, title))
        }
    });

    let (enriched_results, commit_results) = futures_util::future::join(
        futures_util::future::join_all(enrich_futs),
        futures_util::future::join_all(commit_futs),
    )
    .await;

    let mut sha_titles: HashMap<String, String> = HashMap::new();
    for (sha, title) in commit_results.into_iter().flatten() {
        sha_titles.insert(sha, title);
    }

    for (ix, stages_opt, detail_opt) in enriched_results {
        if let Some(stages) = stages_opt {
            pipelines[ix].stages = stages;
        }
        if let Some(dv) = detail_opt {
            if let Some(dur) = dv.get("duration").and_then(|v| v.as_u64()) {
                pipelines[ix].duration_secs = Some(dur);
            }
            let detailed_group = dv
                .get("detailed_status")
                .and_then(|ds| ds.get("group"))
                .and_then(|g| g.as_str())
                .unwrap_or("");
            if detailed_group == "success-with-warnings" {
                pipelines[ix].status = PipelineStatus::Warning;
            }
        }
        if let Some(title) = sha_titles.get(&pipelines[ix].sha) {
            pipelines[ix].commit_title = Some(title.clone());
        }
        pipelines[ix].reconcile_warning_status();
    }

    Ok(ForgePipelinesSnapshot {
        remote,
        current_branch,
        auth_source,
        needs_auth: false,
        auth_hint: None,
        merge_requests,
        pipelines,
    })
}

fn parse_gitlab_pipeline_item(v: &serde_json::Value) -> Option<PipelineRun> {
    let id = v.get("id")?.as_u64()?;
    let sha = v.get("sha").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let short_sha: String = sha.chars().take(8).collect();
    Some(PipelineRun {
        id,
        iid: v.get("iid").and_then(|n| n.as_u64()),
        status: PipelineStatus::from_forge_str(
            v.get("status").and_then(|s| s.as_str()).unwrap_or(""),
        ),
        git_ref: v.get("ref").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        sha,
        short_sha,
        source: v
            .get("source")
            .and_then(|s| s.as_str())
            .unwrap_or("push")
            .to_string(),
        commit_title: None,
        created_at: v
            .get("created_at")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        updated_at: v
            .get("updated_at")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        duration_secs: v.get("duration").and_then(|n| n.as_u64()),
        web_url: v
            .get("web_url")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        stages: Vec::new(),
    })
}

fn parse_gitlab_mr_item(v: &serde_json::Value) -> Option<MergeRequestSummary> {
    let iid = v.get("iid")?.as_u64()?;
    let title = v.get("title")?.as_str()?.trim().to_string();
    let head_pipe = v.get("head_pipeline");
    Some(MergeRequestSummary {
        iid,
        title,
        state: v
            .get("state")
            .and_then(|s| s.as_str())
            .unwrap_or("opened")
            .to_string(),
        source_branch: v
            .get("source_branch")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        target_branch: v
            .get("target_branch")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        author: v
            .get("author")
            .and_then(|a| a.get("name").or_else(|| a.get("username")))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        web_url: v
            .get("web_url")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        auto_merge: v
            .get("merge_when_pipeline_succeeds")
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
            || v.get("auto_merge_enabled")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
        draft: v.get("draft").and_then(|b| b.as_bool()).unwrap_or(false),
        merge_status: v
            .get("detailed_merge_status")
            .or_else(|| v.get("merge_status"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        head_pipeline_id: head_pipe.and_then(|p| p.get("id")).and_then(|n| n.as_u64()),
        head_pipeline_status: head_pipe
            .and_then(|p| p.get("status"))
            .and_then(|s| s.as_str())
            .map(PipelineStatus::from_forge_str),
    })
}

async fn fetch_gitlab_pipeline_stages(
    client: &reqwest::Client,
    remote: &GitForgeRemote,
    pipeline_id: u64,
    token: Option<&str>,
) -> Result<Vec<PipelineStage>> {
    let enc = remote.gitlab_encoded_project();
    let jobs_url = format!(
        "{}/api/v4/projects/{enc}/pipelines/{pipeline_id}/jobs?per_page=100",
        remote.base_url()
    );
    let bridges_url = format!(
        "{}/api/v4/projects/{enc}/pipelines/{pipeline_id}/bridges?per_page=100",
        remote.base_url()
    );

    let mut req = client.get(&jobs_url);
    let mut breq = client.get(&bridges_url);
    if let Some(t) = token {
        req = req.header("PRIVATE-TOKEN", t);
        breq = breq.header("PRIVATE-TOKEN", t);
    }

    let (resp_res, bresp_res) = futures_util::future::join(req.send(), breq.send()).await;
    let resp = resp_res.context("Failed to load GitLab pipeline jobs")?;
    if !resp.status().is_success() {
        bail!("GitLab jobs API returned HTTP {}", resp.status());
    }
    let raw_jobs: Vec<serde_json::Value> = resp.json().await.unwrap_or_default();
    let raw_bridges: Vec<serde_json::Value> = match bresp_res {
        Ok(br) if br.status().is_success() => br.json().await.unwrap_or_default(),
        _ => Vec::new(),
    };

    let mut jobs = Vec::with_capacity(raw_jobs.len() + raw_bridges.len());
    // GitLab returns jobs newest-first; reverse so stages appear in execution order (`build` -> `test` -> `deploy`).
    for v in raw_jobs.into_iter().rev().chain(raw_bridges.into_iter().rev()) {
        let Some(id) = v.get("id").and_then(|n| n.as_u64()) else {
            continue;
        };
        let raw_status = PipelineStatus::from_forge_str(
            v.get("status").and_then(|s| s.as_str()).unwrap_or(""),
        );
        let allow_failure = v
            .get("allow_failure")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        jobs.push(PipelineJob {
            id,
            name: v
                .get("name")
                .and_then(|s| s.as_str())
                .unwrap_or("job")
                .to_string(),
            stage: v
                .get("stage")
                .and_then(|s| s.as_str())
                .unwrap_or("default")
                .to_string(),
            status: raw_status,
            duration_secs: v
                .get("duration")
                .and_then(|n| n.as_f64())
                .map(|d| d.round().max(0.0) as u64),
            web_url: v
                .get("web_url")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            allow_failure,
            runner_name: v
                .get("runner")
                .and_then(|r| r.get("description"))
                .and_then(|s| s.as_str())
                .map(str::to_string),
            can_retry: matches!(
                raw_status,
                PipelineStatus::Failed | PipelineStatus::Canceled | PipelineStatus::Passed
            ),
            can_play: raw_status == PipelineStatus::Manual,
            can_cancel: raw_status.is_active(),
        });
    }
    Ok(group_jobs_into_stages(jobs))
}

// =============================================================================
// GitHub Actions REST API Implementation
// =============================================================================

fn github_api_base(remote: &GitForgeRemote) -> String {
    if remote.host == "github.com" {
        "https://api.github.com".to_string()
    } else {
        format!("{}/api/v3", remote.base_url())
    }
}

async fn fetch_github_snapshot(
    remote: GitForgeRemote,
    current_branch: String,
    token: Option<String>,
    auth_source: Option<String>,
    selected_pipeline_id: Option<u64>,
) -> Result<ForgePipelinesSnapshot> {
    let client = build_http_client()?;
    let api_base = github_api_base(&remote);
    let runs_url = format!(
        "{api_base}/repos/{}/actions/runs?per_page=15",
        remote.project_path
    );
    let mut req = client
        .get(&runs_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(ref t) = token {
        req = req.bearer_auth(t);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("Could not reach GitHub API for `{}`", remote.host))?;
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 || status.as_u16() == 404 {
        let hint = if token.is_none() {
            format!(
                "Connect a GitHub Personal Access Token (or run `gh auth login`) to view workflows and PRs for `{}`.",
                remote.project_path
            )
        } else {
            format!("GitHub API returned HTTP {status}. Verify token scopes (`repo`, `workflow`).")
        };
        return Ok(ForgePipelinesSnapshot {
            remote,
            current_branch,
            auth_source,
            needs_auth: true,
            auth_hint: Some(hint),
            merge_requests: Vec::new(),
            pipelines: Vec::new(),
        });
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("GitHub Actions API returned HTTP {status}: {}", body.trim());
    }

    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    let mut pipelines = Vec::new();
    if let Some(arr) = val.get("workflow_runs").and_then(|v| v.as_array()) {
        for r in arr {
            let Some(id) = r.get("id").and_then(|n| n.as_u64()) else {
                continue;
            };
            let run_status = r.get("status").and_then(|s| s.as_str()).unwrap_or("");
            let conclusion = r.get("conclusion").and_then(|s| s.as_str()).unwrap_or("");
            let mapped = if !conclusion.is_empty() {
                PipelineStatus::from_forge_str(conclusion)
            } else {
                PipelineStatus::from_forge_str(run_status)
            };
            let sha = r
                .get("head_sha")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let short_sha: String = sha.chars().take(8).collect();
            pipelines.push(PipelineRun {
                id,
                iid: r.get("run_number").and_then(|n| n.as_u64()),
                status: mapped,
                git_ref: r
                    .get("head_branch")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                sha,
                short_sha,
                source: r
                    .get("event")
                    .and_then(|s| s.as_str())
                    .unwrap_or("push")
                    .to_string(),
                commit_title: r
                    .get("display_title")
                    .or_else(|| r.get("name"))
                    .and_then(|s| s.as_str())
                    .map(str::to_string),
                created_at: r
                    .get("created_at")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                updated_at: r
                    .get("updated_at")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                duration_secs: None,
                web_url: r
                    .get("html_url")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                stages: Vec::new(),
            });
        }
    }

    // Fetch open Pull Requests.
    let pr_url = format!("{api_base}/repos/{}/pulls?state=open&per_page=10", remote.project_path);
    let mut pr_req = client
        .get(&pr_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(ref t) = token {
        pr_req = pr_req.bearer_auth(t);
    }
    let mut merge_requests = Vec::new();
    if let Ok(pr_resp) = pr_req.send().await
        && pr_resp.status().is_success()
        && let Ok(arr) = pr_resp.json::<Vec<serde_json::Value>>().await
    {
        for pr in arr {
            let Some(iid) = pr.get("number").and_then(|n| n.as_u64()) else {
                continue;
            };
            let title = pr
                .get("title")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            merge_requests.push(MergeRequestSummary {
                iid,
                title,
                state: pr
                    .get("state")
                    .and_then(|s| s.as_str())
                    .unwrap_or("open")
                    .to_string(),
                source_branch: pr
                    .get("head")
                    .and_then(|h| h.get("ref"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                target_branch: pr
                    .get("base")
                    .and_then(|b| b.get("ref"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                author: pr
                    .get("user")
                    .and_then(|u| u.get("login"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                web_url: pr
                    .get("html_url")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                auto_merge: pr.get("auto_merge").is_some_and(|v| !v.is_null()),
                draft: pr.get("draft").and_then(|b| b.as_bool()).unwrap_or(false),
                merge_status: String::new(),
                head_pipeline_id: None,
                head_pipeline_status: None,
            });
        }
    }
    merge_requests.sort_by_key(|mr| mr.source_branch != current_branch);

    let target_idx = selected_pipeline_id
        .and_then(|id| pipelines.iter().position(|p| p.id == id))
        .or_else(|| if pipelines.is_empty() { None } else { Some(0) });
    if let Some(ix) = target_idx {
        let rid = pipelines[ix].id;
        if let Ok(stages) = fetch_github_run_stages(&client, &remote, rid, token.as_deref()).await
        {
            pipelines[ix].stages = stages;
        }
    }

    Ok(ForgePipelinesSnapshot {
        remote,
        current_branch,
        auth_source,
        needs_auth: false,
        auth_hint: None,
        merge_requests,
        pipelines,
    })
}

async fn fetch_github_run_stages(
    client: &reqwest::Client,
    remote: &GitForgeRemote,
    run_id: u64,
    token: Option<&str>,
) -> Result<Vec<PipelineStage>> {
    let api_base = github_api_base(remote);
    let url = format!(
        "{api_base}/repos/{}/actions/runs/{run_id}/jobs?per_page=100",
        remote.project_path
    );
    let mut req = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.context("Failed to load GitHub Actions jobs")?;
    if !resp.status().is_success() {
        bail!("GitHub Actions jobs API returned HTTP {}", resp.status());
    }
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    let mut jobs = Vec::new();
    if let Some(arr) = val.get("jobs").and_then(|v| v.as_array()) {
        for j in arr {
            let Some(id) = j.get("id").and_then(|n| n.as_u64()) else {
                continue;
            };
            let st = j.get("status").and_then(|s| s.as_str()).unwrap_or("");
            let conc = j.get("conclusion").and_then(|s| s.as_str()).unwrap_or("");
            let status = if !conc.is_empty() {
                PipelineStatus::from_forge_str(conc)
            } else {
                PipelineStatus::from_forge_str(st)
            };
            jobs.push(PipelineJob {
                id,
                name: j
                    .get("name")
                    .and_then(|s| s.as_str())
                    .unwrap_or("job")
                    .to_string(),
                stage: j
                    .get("workflow_name")
                    .and_then(|s| s.as_str())
                    .unwrap_or("Jobs")
                    .to_string(),
                status,
                duration_secs: None,
                web_url: j
                    .get("html_url")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
                allow_failure: false,
                runner_name: j
                    .get("runner_name")
                    .and_then(|s| s.as_str())
                    .map(str::to_string),
                can_retry: matches!(
                    status,
                    PipelineStatus::Failed | PipelineStatus::Canceled | PipelineStatus::Passed
                ),
                can_play: false,
                can_cancel: status.is_active(),
            });
        }
    }
    Ok(group_jobs_into_stages(jobs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gitlab_self_hosted_and_github_remotes() {
        let gl_ssh = parse_git_remote_url("git@gitlab.vaa.edu.vn:vau-edu/vaa-ql-vanbang.git")
            .expect("gitlab ssh");
        assert_eq!(gl_ssh.kind, GitForgeKind::GitLab);
        assert_eq!(gl_ssh.host, "gitlab.vaa.edu.vn");
        assert_eq!(gl_ssh.project_path, "vau-edu/vaa-ql-vanbang");
        assert_eq!(gl_ssh.gitlab_encoded_project(), "vau-edu%2Fvaa-ql-vanbang");
        assert!(gl_ssh.token_setup_url().contains("personal_access_tokens"));

        let gl_https =
            parse_git_remote_url("https://git.internal:8443/team/sub/service.git").expect("gl https");
        assert_eq!(gl_https.kind, GitForgeKind::GitLab);
        assert_eq!(gl_https.host, "git.internal:8443");
        assert_eq!(gl_https.project_path, "team/sub/service");

        let gh = parse_git_remote_url("https://github.com/acme/tylos.git").expect("gh https");
        assert_eq!(gh.kind, GitForgeKind::GitHub);
        assert_eq!(gh.host, "github.com");
        assert_eq!(gh.project_path, "acme/tylos");
    }

    #[test]
    fn strips_ansi_codes_and_gitlab_section_markers() {
        let raw = "section_start:1700000:step_script\r\n\x1b[32;1m$ cargo test\x1b[0;m\r\n\x1b[31merror: failed\x1b[0m\r\nsection_end:1700001:step_script\r\n";
        let clean = strip_ansi_escape_codes(raw);
        assert_eq!(clean, "$ cargo test\nerror: failed");
    }

    #[test]
    fn groups_jobs_preserving_stage_order() {
        let mk = |id: u64, name: &str, stage: &str, status: PipelineStatus| PipelineJob {
            id,
            name: name.into(),
            stage: stage.into(),
            status,
            duration_secs: Some(12),
            web_url: String::new(),
            allow_failure: false,
            runner_name: None,
            can_retry: false,
            can_play: false,
            can_cancel: false,
        };
        let stages = group_jobs_into_stages(vec![
            mk(1, "lint", "test", PipelineStatus::Passed),
            mk(2, "unit", "test", PipelineStatus::Failed),
            mk(3, "deploy-prod", "deploy", PipelineStatus::Manual),
        ]);
        assert_eq!(stages.len(), 2);
        assert_eq!(stages[0].name, "test");
        assert_eq!(stages[0].aggregate_status(), PipelineStatus::Failed);
        assert_eq!(stages[1].name, "deploy");
        assert_eq!(stages[1].aggregate_status(), PipelineStatus::Manual);
    }

    #[test]
    fn reconciles_allowed_failure_warning_and_formats_mr_refs() {
        let mut run = PipelineRun {
            id: 21826,
            iid: None,
            status: PipelineStatus::Passed,
            git_ref: "refs/merge-requests/103/head".into(),
            sha: "f39debcf123456".into(),
            short_sha: "f39debcf".into(),
            source: "merge_request_event".into(),
            commit_title: Some("Merge branch 'dev' into 'main'".into()),
            created_at: String::new(),
            updated_at: String::new(),
            duration_secs: Some(189),
            web_url: String::new(),
            stages: vec![PipelineStage {
                name: "deploy".into(),
                jobs: vec![
                    PipelineJob {
                        id: 1,
                        name: "smoke_check".into(),
                        stage: "deploy".into(),
                        status: PipelineStatus::Failed,
                        duration_secs: Some(10),
                        web_url: String::new(),
                        allow_failure: true,
                        runner_name: None,
                        can_retry: true,
                        can_play: false,
                        can_cancel: false,
                    },
                    PipelineJob {
                        id: 2,
                        name: "deploy_prod".into(),
                        stage: "deploy".into(),
                        status: PipelineStatus::Manual,
                        duration_secs: None,
                        web_url: String::new(),
                        allow_failure: false,
                        runner_name: None,
                        can_retry: false,
                        can_play: true,
                        can_cancel: false,
                    },
                ],
            }],
        };
        assert_eq!(run.display_ref_label(), "MR !103");
        assert_eq!(run.stages[0].aggregate_status(), PipelineStatus::Warning);
        run.reconcile_warning_status();
        assert_eq!(run.status, PipelineStatus::Warning);
        assert_eq!(run.manual_jobs().len(), 1);
    }
}
