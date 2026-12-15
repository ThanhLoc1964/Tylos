//! Multi-turn tool-calling agent loop, cancellable permission gate, and workspace tools.

use crate::hardware::HardwareProfile;
use crate::providers::{
    ChatMessage, ChatRole, LlmCompletion, LlmProviderConfig, LlmStreamDelta, ToolCallRequest,
    stream_llm_chat,
};
use crate::sandbox::{ToolPolicyDecision, evaluate_tool_policy};
use crate::sidecar::ManagedSidecar;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use lsp_types::{Diagnostic, Position};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tylos_editor::{LineEnding, detect_language, load_text_file, save_text_file};
use tylos_git::{diff_worktree_vs_base, get_file_diff, inspect_repo};
use tylos_lsp::LspManager;
use tylos_search::{
    SearchOptions, extract_document_symbols, fuzzy_filter_files, fuzzy_filter_symbols,
    index_workspace_files, index_workspace_symbols, search_workspace,
};
use tylos_terminal::{
    TerminalSession, TerminalSpawnOptions, TerminalStatus, read_persisted_log_from,
    resolve_command_for_spawn,
};
use tylos_workspace::{
    HookEventKind, PermissionPolicyConfig, PlanStep, PlanStepStatus, TaskArtifact,
    TaskArtifactKind, WorkspaceRoot, append_memory_entry, dunce_canonicalize, read_memories,
    run_lifecycle_hooks, search_memories,
};

pub use crate::providers::ToolDefinition;

const MAX_READ_FILE_OUTPUT_BYTES: usize = 48 * 1024;
const MAX_SEARCH_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_FIND_FILES_OUTPUT_BYTES: usize = 24 * 1024;
const MAX_GIT_DIFF_OUTPUT_BYTES: usize = 48 * 1024;
const MAX_RUN_COMMAND_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_ANY_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Boxed `Send` future alias used by [`ToolExecutor`] and [`PermissionGate`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

static TEMP_RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Race-free cancellation token built on `AtomicBool` + `tokio::sync::Notify`.
#[derive(Debug, Clone, Default)]
pub struct AgentCancellation {
    inner: Arc<CancellationInner>,
}

#[derive(Debug, Default)]
struct CancellationInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl AgentCancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves immediately if already cancelled, or as soon as [`Self::cancel`] is called.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.inner.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Async tool execution backend (built-in workspace tools, MCP servers, or composites).
pub trait ToolExecutor: Send + Sync {
    fn list_tools(&self) -> Vec<ToolDefinition>;
    fn has_tool(&self, name: &str) -> bool {
        self.list_tools().iter().any(|t| t.name == name)
    }
    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<String>>;
}

/// Decision returned by a [`PermissionGate`] for a tool call requiring user approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowAlways,
    Deny(String),
}

/// Interactive approval gate consulted before executing tools marked `requires_approval`.
pub trait PermissionGate: Send + Sync {
    fn request_approval<'a>(
        &'a self,
        call: &'a ToolCallRequest,
        cancel: &'a AgentCancellation,
    ) -> BoxFuture<'a, Result<ApprovalDecision>>;
}

/// Convenience [`PermissionGate`] that approves all tool calls without prompting.
#[derive(Debug, Default, Clone, Copy)]
pub struct AutoApproveGate;

impl PermissionGate for AutoApproveGate {
    fn request_approval<'a>(
        &'a self,
        _call: &'a ToolCallRequest,
        _cancel: &'a AgentCancellation,
    ) -> BoxFuture<'a, Result<ApprovalDecision>> {
        Box::pin(async { Ok(ApprovalDecision::AllowOnce) })
    }
}

/// Convenience [`PermissionGate`] that denies any tool requiring approval.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllGate;

impl PermissionGate for DenyAllGate {
    fn request_approval<'a>(
        &'a self,
        call: &'a ToolCallRequest,
        _cancel: &'a AgentCancellation,
    ) -> BoxFuture<'a, Result<ApprovalDecision>> {
        let name = call.name.clone();
        Box::pin(async move {
            Ok(ApprovalDecision::Deny(format!(
                "Execution of '{name}' denied by policy"
            )))
        })
    }
}

/// Shared diagnostics cache populated externally by `LspManager` `diag_rx` drains.
pub type DiagnosticsCache = Arc<RwLock<HashMap<PathBuf, Vec<Diagnostic>>>>;

/// Optional full-text search callback over past external/local agent sessions (SQLite FTS5).
pub type SessionSearchFn = Arc<dyn Fn(&str, usize) -> String + Send + Sync>;

/// Built-in workspace tools backed by `tylos-editor`, `tylos-search`, `tylos-git`,
/// `tylos-lsp`, and `tylos-terminal`.
pub struct BuiltinWorkspaceTools {
    workspace_root: PathBuf,
    canonical_root: PathBuf,
    task_id: Option<String>,
    extra_write_roots: Vec<PathBuf>,
    extra_read_roots: Vec<PathBuf>,
    lsp_manager: Option<Arc<LspManager>>,
    diagnostics_cache: Option<DiagnosticsCache>,
    opened_lsp_docs: Arc<Mutex<HashSet<PathBuf>>>,
    subagent_provider: Option<LlmProviderConfig>,
    parent_cancel_slot: Option<Arc<std::sync::RwLock<AgentCancellation>>>,
    session_search_fn: Option<SessionSearchFn>,
}

impl BuiltinWorkspaceTools {
    pub fn new(
        workspace_root: PathBuf,
        lsp_manager: Option<Arc<LspManager>>,
        diagnostics_cache: Option<DiagnosticsCache>,
        opened_lsp_docs: Arc<Mutex<HashSet<PathBuf>>>,
    ) -> Self {
        let canonical_root = dunce_canonicalize(&workspace_root);
        Self {
            workspace_root,
            canonical_root,
            task_id: None,
            extra_write_roots: Vec::new(),
            extra_read_roots: Vec::new(),
            lsp_manager,
            diagnostics_cache,
            opened_lsp_docs,
            subagent_provider: None,
            parent_cancel_slot: None,
            session_search_fn: None,
        }
    }

    /// Attaches an FTS5 session search provider so agents can autonomously search past conversations.
    pub fn with_session_search(mut self, search_fn: SessionSearchFn) -> Self {
        self.session_search_fn = Some(search_fn);
        self
    }

    /// Links spawned subagents to the parent session's active cancellation token slot so
    /// cancelling the parent turn immediately stops any running subagent.
    pub fn with_parent_cancel_slot(
        mut self,
        slot: Arc<std::sync::RwLock<AgentCancellation>>,
    ) -> Self {
        self.parent_cancel_slot = Some(slot);
        self
    }

    /// Configures an LLM provider used by `spawn_subagent` for delegated research/analysis subtasks.
    pub fn with_subagent_provider(mut self, provider: LlmProviderConfig) -> Self {
        self.subagent_provider = Some(provider);
        self
    }

    /// Associates spawned shell/background jobs with an Agent task ID.
    pub fn with_task_id(mut self, task_id: impl Into<String>) -> Self {
        let tid = task_id.into();
        if !tid.trim().is_empty() {
            self.task_id = Some(tid);
        }
        self
    }

    /// Configures additional canonicalized workspace roots (multi-root `.code-workspace`)
    /// and read-only roots (e.g. `~/.tylos/skills`, attachments).
    pub fn with_extra_roots(
        mut self,
        extra_write_roots: Vec<PathBuf>,
        extra_read_roots: Vec<PathBuf>,
    ) -> Self {
        self.extra_write_roots = extra_write_roots
            .into_iter()
            .filter(|p| p.exists())
            .map(|p| dunce_canonicalize(&p))
            .collect();
        self.extra_read_roots = extra_read_roots
            .into_iter()
            .filter(|p| p.exists())
            .map(|p| dunce_canonicalize(&p))
            .collect();
        self
    }

    fn is_within_write_roots(&self, resolved: &Path) -> bool {
        resolved.starts_with(&self.canonical_root)
            || self
                .extra_write_roots
                .iter()
                .any(|r| resolved.starts_with(r))
    }

    fn is_within_read_roots(&self, resolved: &Path) -> bool {
        self.is_within_write_roots(resolved)
            || self
                .extra_read_roots
                .iter()
                .any(|r| resolved.starts_with(r))
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Resolves `raw_path` strictly inside `workspace_root` (or configured multi-root folders),
    /// rejecting `..` escapes and symlinks/paths outside the allowed boundary.
    pub fn resolve_workspace_path(&self, raw_path: &str, must_exist: bool) -> Result<PathBuf> {
        self.resolve_confined_path(raw_path, must_exist, false)
    }

    /// Resolves `raw_path` for read-only access (also permitting configured `extra_read_roots`,
    /// such as `~/.tylos/skills` for global skills).
    pub fn resolve_read_path(&self, raw_path: &str) -> Result<PathBuf> {
        self.resolve_confined_path(raw_path, true, true)
    }

    fn resolve_confined_path(
        &self,
        raw_path: &str,
        must_exist: bool,
        read_only: bool,
    ) -> Result<PathBuf> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            bail!("path must not be empty");
        }

        let input = Path::new(trimmed);
        let candidate = if input.is_absolute() {
            normalize_lexical_absolute(input)?
        } else {
            let mut stack: Vec<std::ffi::OsString> = Vec::new();
            for comp in input.components() {
                match comp {
                    Component::CurDir => {}
                    Component::Normal(seg) => stack.push(seg.to_os_string()),
                    Component::ParentDir => {
                        if stack.pop().is_none() {
                            bail!(
                                "path '{}' escapes workspace root '{}'",
                                raw_path,
                                self.workspace_root.display()
                            );
                        }
                    }
                    Component::RootDir | Component::Prefix(_) => {
                        bail!("invalid path component in '{raw_path}'");
                    }
                }
            }
            let mut joined = self.canonical_root.clone();
            for seg in stack {
                joined.push(seg);
            }
            joined
        };

        if must_exist {
            if fs::symlink_metadata(&candidate).is_err() {
                bail!("path does not exist: {}", candidate.display());
            }
            let resolved = strict_canonicalize(&candidate)?;
            let allowed = if read_only {
                self.is_within_read_roots(&resolved)
            } else {
                self.is_within_write_roots(&resolved)
            };
            if !allowed {
                bail!(
                    "resolved path '{}' escapes workspace root '{}'",
                    resolved.display(),
                    self.canonical_root.display()
                );
            }
            return Ok(resolved);
        }

        // For paths that may not exist yet (`write_file`), walk up using `symlink_metadata`
        // (not `Path::exists`) so dangling symlinks / reparse points are never skipped, then
        // strictly canonicalize the existing ancestor and verify it stays inside `canonical_root`.
        let mut ancestor = candidate.as_path();
        let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
        while fs::symlink_metadata(ancestor).is_err() {
            let Some(name) = ancestor.file_name() else {
                bail!(
                    "path '{}' has no existing ancestor inside workspace",
                    candidate.display()
                );
            };
            tail.push(name);
            ancestor = ancestor.parent().ok_or_else(|| {
                anyhow::anyhow!("path '{}' has no valid parent", candidate.display())
            })?;
        }
        let ancestor_meta = fs::symlink_metadata(ancestor).with_context(|| {
            format!("failed to inspect ancestor '{}'", ancestor.display())
        })?;
        if ancestor_meta.file_type().is_symlink() && fs::canonicalize(ancestor).is_err() {
            bail!(
                "path '{}' traverses a dangling symlink '{}'",
                candidate.display(),
                ancestor.display()
            );
        }
        let resolved_ancestor = strict_canonicalize(ancestor)?;
        let allowed = if read_only {
            self.is_within_read_roots(&resolved_ancestor)
        } else {
            self.is_within_write_roots(&resolved_ancestor)
        };
        if !allowed {
            bail!(
                "path '{}' escapes workspace root '{}'",
                candidate.display(),
                self.canonical_root.display()
            );
        }
        let mut out = resolved_ancestor;
        for seg in tail.into_iter().rev() {
            out.push(seg);
        }
        Ok(out)
    }

    fn workspace_root_struct(&self) -> WorkspaceRoot {
        let name = self
            .workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();
        WorkspaceRoot {
            name,
            path: self.workspace_root.clone(),
            is_git_repo: self.workspace_root.join(".git").exists(),
        }
    }

    async fn exec_read_file(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let resolved = self.resolve_read_path(path_str)?;
        let loaded = load_text_file(&resolved)?;

        let start_line = args
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|v| v.max(1) as usize);
        let end_line = args
            .get("end_line")
            .and_then(Value::as_u64)
            .map(|v| v.max(1) as usize);

        let lines: Vec<&str> = loaded.content.lines().collect();
        if lines.is_empty() {
            return Ok(format!(
                "File: {} (empty, language: {})",
                self.rel_display(&resolved),
                loaded.language
            ));
        }

        let start_idx = start_line.unwrap_or(1).saturating_sub(1);
        if start_idx >= lines.len() {
            return Ok(format!(
                "File: {} (requested start_line {} exceeds total {} lines, language: {})",
                self.rel_display(&resolved),
                start_idx + 1,
                lines.len(),
                loaded.language
            ));
        }
        let end_idx = end_line
            .unwrap_or(lines.len())
            .min(lines.len())
            .max(start_idx + 1);

        let mut out = format!(
            "File: {} (lines {}-{} of {}, language: {})\n",
            self.rel_display(&resolved),
            start_idx + 1,
            end_idx,
            lines.len(),
            loaded.language
        );
        for (idx, line) in lines[start_idx..end_idx].iter().enumerate() {
            out.push_str(&format!("{:>4} | {}\n", start_idx + idx + 1, line));
        }
        Ok(truncate_tool_output_head_tail(
            &out,
            MAX_READ_FILE_OUTPUT_BYTES,
        ))
    }

    async fn notify_lsp_file_updated(&self, resolved: &Path, content: &str) -> bool {
        let Some(manager) = &self.lsp_manager else {
            return false;
        };
        let lang = detect_language(resolved);
        match manager.existing_client(&self.workspace_root, lang).await {
            Some(client) => {
                let mut opened = self.opened_lsp_docs.lock().await;
                if opened.contains(resolved) {
                    if client.did_change(resolved, content).is_err() {
                        opened.remove(resolved);
                        return false;
                    }
                } else if client.did_open(resolved, lang, content).is_ok() {
                    opened.insert(resolved.to_path_buf());
                } else {
                    return false;
                }
                let _ = client.did_save(resolved, content);
                true
            }
            None => {
                // If no live client exists (e.g. server restarted), ensure the next
                // LSP query re-opens with fresh content from disk.
                self.opened_lsp_docs.lock().await.remove(resolved);
                false
            }
        }
    }

    /// Waits briefly for active LSP diagnostics after a file mutation and formats
    /// any Errors/Warnings so the agent can self-correct compile/type issues immediately.
    async fn post_edit_diagnostics_feedback(&self, resolved: &Path, lsp_notified: bool) -> String {
        if !lsp_notified {
            return String::new();
        }
        let Some(cache) = &self.diagnostics_cache else {
            return String::new();
        };
        tokio::time::sleep(Duration::from_millis(180)).await;
        let Ok(guard) = cache.read() else {
            return String::new();
        };
        let target_canon = dunce_canonicalize(resolved);
        let diags = guard.get(resolved).or_else(|| {
            guard.iter().find_map(|(k, v)| {
                let kc = dunce_canonicalize(k);
                if kc == target_canon
                    || kc
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&target_canon.to_string_lossy())
                {
                    Some(v)
                } else {
                    None
                }
            })
        });
        let Some(diags) = diags else {
            return String::new();
        };
        let mut important: Vec<String> = Vec::new();
        let mut err_cnt = 0usize;
        let mut warn_cnt = 0usize;
        for d in diags {
            let sev = match d.severity {
                Some(lsp_types::DiagnosticSeverity::ERROR) => {
                    err_cnt += 1;
                    "ERROR"
                }
                Some(lsp_types::DiagnosticSeverity::WARNING) => {
                    warn_cnt += 1;
                    "WARN"
                }
                _ => continue,
            };
            if important.len() < 10 {
                important.push(format!(
                    "  [{sev}] L{}:{}: {}",
                    d.range.start.line + 1,
                    d.range.start.character + 1,
                    d.message.lines().next().unwrap_or(&d.message).trim()
                ));
            }
        }
        if important.is_empty() {
            return String::new();
        }
        let rel = self.rel_display(resolved);
        let more = (err_cnt + warn_cnt).saturating_sub(important.len());
        let suffix = if more > 0 {
            format!("\n  ... and {more} more diagnostic(s)")
        } else {
            String::new()
        };
        format!(
            "\n\nLSP Diagnostics for {rel} ({err_cnt} error(s), {warn_cnt} warning(s)):\n{}{}",
            important.join("\n"),
            suffix
        )
    }

    async fn exec_write_file(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let content = required_str(&args, "content")?;
        let resolved = self.resolve_workspace_path(path_str, false)?;

        if let Some(parent) = resolved.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create parent directory {}", parent.display())
            })?;
        }

        let line_ending = if resolved.is_file() {
            load_text_file(&resolved)
                .map(|l| l.line_ending)
                .unwrap_or(LineEnding::Lf)
        } else {
            LineEnding::Lf
        };

        save_text_file(&resolved, content, line_ending)?;
        let normalized_content = content.replace("\r\n", "\n");
        let lsp_notified = self
            .notify_lsp_file_updated(&resolved, &normalized_content)
            .await;
        let diag_note = self
            .post_edit_diagnostics_feedback(&resolved, lsp_notified)
            .await;
        Ok(format!(
            "Wrote {} bytes to {}{diag_note}",
            content.len(),
            self.rel_display(&resolved)
        ))
    }

    async fn exec_edit_file(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let old_text = required_str(&args, "old_text")?.replace("\r\n", "\n");
        let new_text = required_str(&args, "new_text")?.replace("\r\n", "\n");
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if old_text.is_empty() {
            bail!("old_text must not be empty");
        }

        let resolved = self.resolve_workspace_path(path_str, true)?;
        let loaded = load_text_file(&resolved)?;
        let count = loaded.content.matches(&old_text).count();
        if count == 0 {
            bail!("old_text was not found in {}", self.rel_display(&resolved));
        }
        if count > 1 && !replace_all {
            bail!(
                "old_text matched {count} times in {}; provide more context or set replace_all=true",
                self.rel_display(&resolved)
            );
        }

        let updated = if replace_all {
            loaded.content.replace(&old_text, &new_text)
        } else {
            loaded.content.replacen(&old_text, &new_text, 1)
        };
        save_text_file(&resolved, &updated, loaded.line_ending)?;
        let lsp_notified = self.notify_lsp_file_updated(&resolved, &updated).await;
        let diag_note = self
            .post_edit_diagnostics_feedback(&resolved, lsp_notified)
            .await;

        Ok(format!(
            "Applied {count} replacement(s) in {}{diag_note}",
            self.rel_display(&resolved)
        ))
    }

    async fn exec_search_text(&self, args: Value) -> Result<String> {
        let query = required_str(&args, "query")?;
        let opts = SearchOptions {
            query: query.to_string(),
            case_sensitive: args
                .get("case_sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            use_regex: args
                .get("use_regex")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            whole_word: args
                .get("whole_word")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            include_glob: args
                .get("include_glob")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            exclude_glob: args
                .get("exclude_glob")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            show_ignored: false,
            max_results: args
                .get("max_results")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .clamp(1, 500) as usize,
        };

        let root = self.workspace_root_struct();
        let hits = tokio::task::spawn_blocking(move || search_workspace(&[root], &opts))
            .await
            .context("search task panicked")??;

        if hits.is_empty() {
            return Ok("No matches found.".to_string());
        }

        let mut out = format!("Found {} match(es):\n", hits.len());
        for hit in hits {
            let rel = hit.relative_path.to_string_lossy().replace('\\', "/");
            out.push_str(&format!(
                "{rel}:{}:{}: {}\n",
                hit.line_number, hit.column, hit.line_text
            ));
        }
        Ok(truncate_tool_output_head_tail(
            &out,
            MAX_SEARCH_OUTPUT_BYTES,
        ))
    }

    async fn exec_find_files(&self, args: Value) -> Result<String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 500) as usize;
        let root = self.workspace_root_struct();

        let ranked = tokio::task::spawn_blocking(move || {
            let files = index_workspace_files(&[root], false, 20_000);
            fuzzy_filter_files(&files, &query, limit)
        })
        .await
        .context("find_files task panicked")?;

        if ranked.is_empty() {
            return Ok("No matching files found.".to_string());
        }

        let mut out = String::new();
        for item in ranked {
            out.push_str(&item.entry.display_path);
            out.push('\n');
        }
        Ok(truncate_tool_output_head_tail(
            &out,
            MAX_FIND_FILES_OUTPUT_BYTES,
        ))
    }

    async fn exec_git_status(&self) -> Result<String> {
        let root = self.workspace_root.clone();
        let state = tokio::task::spawn_blocking(move || inspect_repo(&root))
            .await
            .context("git_status task panicked")??;

        let mut out = format!(
            "Branch: {} (ahead {}, behind {})\nStaged ({}):\n",
            state.summary.branch,
            state.summary.ahead,
            state.summary.behind,
            state.staged.len()
        );
        for f in &state.staged {
            out.push_str(&format!("  {} {}\n", f.status.badge(), f.path));
        }
        out.push_str(&format!("Unstaged ({}):\n", state.unstaged.len()));
        for f in &state.unstaged {
            out.push_str(&format!("  {} {}\n", f.status.badge(), f.path));
        }
        Ok(out)
    }

    async fn exec_git_diff(&self, args: Value) -> Result<String> {
        let path_opt = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
        let untracked = args
            .get("untracked")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let Some(path_str) = path_opt else {
            let root = self.workspace_root.clone();
            let summary = tokio::task::spawn_blocking(move || diff_worktree_vs_base(&root, "HEAD"))
                .await
                .context("workspace git_diff task panicked")??;
            if summary.raw_patch.trim().is_empty() {
                return Ok("No workspace diff against HEAD.".to_string());
            }
            return Ok(truncate_tool_output_head_tail(
                &summary.raw_patch,
                MAX_GIT_DIFF_OUTPUT_BYTES,
            ));
        };

        let resolved = self.resolve_workspace_path(path_str, untracked)?;
        let rel = resolved
            .strip_prefix(&self.canonical_root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");

        let root = self.workspace_root.clone();
        let diff = tokio::task::spawn_blocking(move || {
            get_file_diff(&root, &rel, staged, untracked)
        })
        .await
        .context("git_diff task panicked")??;

        if diff.raw_patch.trim().is_empty() {
            Ok(format!("No diff for '{}'.", diff.rel_path))
        } else {
            Ok(truncate_tool_output_head_tail(
                &diff.raw_patch,
                MAX_GIT_DIFF_OUTPUT_BYTES,
            ))
        }
    }

    async fn exec_list_dir(&self, args: Value) -> Result<String> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let resolved = if raw_path == "." {
            self.canonical_root.clone()
        } else {
            self.resolve_workspace_path(raw_path, true)?
        };
        let entries = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut rows = Vec::new();
            for dent in fs::read_dir(&resolved)
                .with_context(|| format!("failed to read directory {}", resolved.display()))?
            {
                let Ok(dent) = dent else { continue };
                let name = dent.file_name().to_string_lossy().to_string();
                let meta = dent.metadata().ok();
                let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                if is_dir {
                    rows.push(format!("[dir]  {name}/"));
                } else {
                    rows.push(format!("[file] {name} ({size} B)"));
                }
            }
            rows.sort();
            Ok(rows)
        })
        .await
        .context("list_dir task panicked")??;
        if entries.is_empty() {
            Ok(format!("Directory '{raw_path}' is empty."))
        } else {
            Ok(truncate_tool_output_head_tail(
                &entries.join("\n"),
                MAX_FIND_FILES_OUTPUT_BYTES,
            ))
        }
    }

    async fn exec_delete_file(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let resolved = self.resolve_workspace_path(path_str, true)?;
        if resolved == self.canonical_root {
            bail!("refusing to delete workspace root");
        }
        let target = resolved.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if target.is_dir() {
                fs::remove_dir_all(&target)
                    .with_context(|| format!("failed to remove directory {}", target.display()))?;
            } else {
                fs::remove_file(&target)
                    .with_context(|| format!("failed to remove file {}", target.display()))?;
            }
            Ok(())
        })
        .await
        .context("delete_file task panicked")??;
        Ok(format!("Deleted '{}'.", self.rel_display(&resolved)))
    }

    async fn exec_move_file(&self, args: Value) -> Result<String> {
        let from_str = required_str(&args, "from")?;
        let to_str = required_str(&args, "to")?;
        let from_path = self.resolve_workspace_path(from_str, true)?;
        let to_path = self.resolve_workspace_path(to_str, false)?;
        let f_bg = from_path.clone();
        let t_bg = to_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            if let Some(parent) = t_bg.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&f_bg, &t_bg).with_context(|| {
                format!("failed to move {} -> {}", f_bg.display(), t_bg.display())
            })?;
            Ok(())
        })
        .await
        .context("move_file task panicked")??;
        Ok(format!(
            "Moved '{}' -> '{}'.",
            self.rel_display(&from_path),
            self.rel_display(&to_path)
        ))
    }

    async fn exec_batch_edit(&self, args: Value) -> Result<String> {
        let edits = args
            .get("edits")
            .and_then(Value::as_array)
            .context("missing 'edits' array")?;
        if edits.is_empty() {
            bail!("'edits' array must not be empty");
        }

        // Atomic staging: validate & apply every edit in memory first so a failing item
        // never leaves partial writes on disk.
        let mut staged: HashMap<PathBuf, (String, LineEnding)> = HashMap::new();
        let mut order: Vec<PathBuf> = Vec::new();
        let mut summaries: Vec<String> = Vec::new();

        for (i, item) in edits.iter().enumerate() {
            let path_str = required_str(item, "path")
                .with_context(|| format!("batch_edit item #{i} missing path"))?;
            let old_text = required_str(item, "old_text")
                .with_context(|| format!("batch_edit item #{i} missing old_text"))?
                .replace("\r\n", "\n");
            let new_text = required_str(item, "new_text")
                .with_context(|| format!("batch_edit item #{i} missing new_text"))?
                .replace("\r\n", "\n");
            let replace_all = item
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if old_text.is_empty() {
                bail!("batch_edit item #{i}: old_text must not be empty");
            }
            let resolved = self
                .resolve_workspace_path(path_str, true)
                .with_context(|| format!("batch_edit item #{i} path error"))?;
            if !staged.contains_key(&resolved) {
                let loaded = load_text_file(&resolved)
                    .with_context(|| format!("batch_edit item #{i} load error"))?;
                staged.insert(resolved.clone(), (loaded.content, loaded.line_ending));
                order.push(resolved.clone());
            }
            let (content, _) = staged.get_mut(&resolved).expect("staged entry");
            let count = content.matches(&old_text).count();
            if count == 0 {
                bail!(
                    "batch_edit item #{i} failed: old_text was not found in {}",
                    self.rel_display(&resolved)
                );
            }
            if count > 1 && !replace_all {
                bail!(
                    "batch_edit item #{i} failed: old_text matched {count} times in {}; provide more context or set replace_all=true",
                    self.rel_display(&resolved)
                );
            }
            *content = if replace_all {
                content.replace(&old_text, &new_text)
            } else {
                content.replacen(&old_text, &new_text, 1)
            };
            summaries.push(format!(
                "Applied {count} replacement(s) in {}",
                self.rel_display(&resolved)
            ));
        }

        // All edits succeeded in memory — commit every staged file to disk.
        let mut diag_notes = Vec::new();
        for resolved in &order {
            if let Some((updated, line_ending)) = staged.get(resolved) {
                save_text_file(resolved, updated, *line_ending)?;
                let lsp_notified = self.notify_lsp_file_updated(resolved, updated).await;
                let note = self
                    .post_edit_diagnostics_feedback(resolved, lsp_notified)
                    .await;
                if !note.is_empty() {
                    diag_notes.push(note);
                }
            }
        }
        Ok(format!("{}{}", summaries.join("\n"), diag_notes.join("")))
    }

    async fn exec_apply_patch(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let patch_text = required_str(&args, "patch")?;
        let resolved = self.resolve_workspace_path(path_str, true)?;
        let loaded = load_text_file(&resolved)?;
        let mut lines: Vec<String> = loaded.content.lines().map(ToString::to_string).collect();
        let trailing_nl = loaded.content.ends_with('\n');
        let mut hunks_applied = 0usize;

        let patch_lines: Vec<&str> = patch_text.lines().collect();
        let mut i = 0usize;
        let mut line_delta: isize = 0;
        while i < patch_lines.len() {
            let line = patch_lines[i];
            if let Some(rest) = line.strip_prefix("@@ -")
                && let Some((old_part, _)) = rest.split_once(' ')
            {
                let start_1: usize = old_part
                    .split(',')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
                let expected_cursor =
                    ((start_1.saturating_sub(1)) as isize + line_delta).max(0) as usize;
                i += 1;

                // Collect full hunk operations so we validate BOTH context (' ') and removed ('-')
                // lines strictly as a contiguous block before mutating the buffer.
                let mut old_block: Vec<&str> = Vec::new();
                let mut new_block: Vec<String> = Vec::new();
                while i < patch_lines.len() && !patch_lines[i].starts_with("@@ ") {
                    let pl = patch_lines[i];
                    if let Some(added) = pl.strip_prefix('+') {
                        new_block.push(added.to_string());
                    } else if let Some(removed) = pl.strip_prefix('-') {
                        old_block.push(removed);
                    } else if let Some(ctx) = pl.strip_prefix(' ') {
                        old_block.push(ctx);
                        new_block.push(ctx.to_string());
                    } else if pl == r"\ No newline at end of file" {
                        // Standard unified diff footer marker; ignore.
                    } else if !pl.is_empty() {
                        bail!(
                            "apply_patch malformed hunk line (must start with ' ', '+', or '-'): '{pl}'"
                        );
                    }
                    i += 1;
                }

                // Locate exact contiguous `old_block` at `expected_cursor`, or within ±40 lines if shifted.
                let match_pos = if old_block.is_empty() {
                    Some(expected_cursor.min(lines.len()))
                } else {
                    let matches_at = |pos: usize| -> bool {
                        pos + old_block.len() <= lines.len()
                            && old_block
                                .iter()
                                .enumerate()
                                .all(|(k, exp)| lines[pos + k] == *exp)
                    };
                    if matches_at(expected_cursor) {
                        Some(expected_cursor)
                    } else {
                        let mut found = None;
                        const MAX_FUZZ_OFFSET: usize = 40;
                        for delta in 1..=MAX_FUZZ_OFFSET {
                            if expected_cursor >= delta && matches_at(expected_cursor - delta) {
                                found = Some(expected_cursor - delta);
                                break;
                            }
                            if matches_at(expected_cursor + delta) {
                                found = Some(expected_cursor + delta);
                                break;
                            }
                        }
                        found
                    }
                };

                let Some(pos) = match_pos else {
                    bail!(
                        "apply_patch hunk #{} context mismatch near line {} in '{}'; re-read the file before patching",
                        hunks_applied + 1,
                        start_1,
                        self.rel_display(&resolved)
                    );
                };

                let old_len = old_block.len();
                let new_len = new_block.len();
                lines.splice(pos..(pos + old_len), new_block);
                line_delta += new_len as isize - old_len as isize;
                hunks_applied += 1;
                continue;
            }
            i += 1;
        }
        if hunks_applied == 0 {
            bail!("apply_patch found no valid @@ hunk headers");
        }
        let mut updated = lines.join("\n");
        if trailing_nl {
            updated.push('\n');
        }
        save_text_file(&resolved, &updated, loaded.line_ending)?;
        let lsp_notified = self.notify_lsp_file_updated(&resolved, &updated).await;
        let diag_note = self
            .post_edit_diagnostics_feedback(&resolved, lsp_notified)
            .await;
        Ok(format!(
            "Applied {hunks_applied} hunk(s) to '{}'.{diag_note}",
            self.rel_display(&resolved)
        ))
    }

    async fn exec_symbol_outline(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let resolved = self.resolve_workspace_path(path_str, true)?;
        let display = self.rel_display(&resolved);
        let content = load_text_file(&resolved)?.content;
        let syms = extract_document_symbols(&resolved, &display, &content);
        if syms.is_empty() {
            return Ok(format!("No symbols detected in '{display}'."));
        }
        let out: Vec<String> = syms
            .into_iter()
            .map(|s| format!("L{:<4} [{}] {} — {}", s.line, s.kind.label(), s.name, s.detail))
            .collect();
        Ok(truncate_tool_output_head_tail(
            &out.join("\n"),
            MAX_FIND_FILES_OUTPUT_BYTES,
        ))
    }

    async fn exec_workspace_symbols(&self, args: Value) -> Result<String> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_string();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(40)
            .clamp(1, 200) as usize;
        let root = self.workspace_root.clone();
        let results = tokio::task::spawn_blocking(move || {
            let is_git_repo = root.join(".git").exists();
            let ws_root = WorkspaceRoot {
                name: root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("workspace")
                    .to_string(),
                path: root,
                is_git_repo,
            };
            let files = index_workspace_files(&[ws_root], false, 2000);
            let syms = index_workspace_symbols(&files, 4000);
            fuzzy_filter_symbols(&syms, &query, limit)
        })
        .await
        .context("workspace_symbols task panicked")?;
        if results.is_empty() {
            return Ok("No matching workspace symbols found.".to_string());
        }
        let lines: Vec<String> = results
            .into_iter()
            .map(|r| {
                format!(
                    "[{}] {} ({}:{})",
                    r.entry.kind.label(),
                    r.entry.name,
                    r.entry.display_path,
                    r.entry.line
                )
            })
            .collect();
        Ok(lines.join("\n"))
    }

    async fn exec_web_fetch(&self, args: Value) -> Result<String> {
        let url = required_str(&args, "url")?;
        let text = fetch_url_readable(url).await?;
        Ok(truncate_tool_output_head_tail(
            &text,
            MAX_SEARCH_OUTPUT_BYTES,
        ))
    }

    async fn exec_todo_plan(&self, args: Value) -> Result<String> {
        let steps = args
            .get("steps")
            .and_then(Value::as_array)
            .context("missing 'steps' array")?;
        let summary: Vec<String> = steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let title = s.get("title").and_then(Value::as_str).unwrap_or("Step");
                let status = s.get("status").and_then(Value::as_str).unwrap_or("pending");
                format!("{}. [{}] {}", i + 1, status, title)
            })
            .collect();
        Ok(format!("Updated plan ({} steps):\n{}", summary.len(), summary.join("\n")))
    }

    async fn exec_create_artifact(&self, args: Value) -> Result<String> {
        let title = required_str(&args, "title")?;
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or("note");
        let content = required_str(&args, "content")?;
        Ok(format!(
            "Recorded {kind} artifact '{title}' ({} bytes).",
            content.len()
        ))
    }

    async fn ensure_lsp_client_and_open(
        &self,
        resolved: &Path,
    ) -> Result<Arc<tylos_lsp::LspClient>> {
        let manager = self
            .lsp_manager
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("LSP manager is not configured for this session"))?;
        let lang = detect_language(resolved);
        let client = manager
            .client_for_file(&self.workspace_root, lang)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No active or installed LSP server for language '{lang}' ({})",
                    self.rel_display(resolved)
                )
            })?;

        let mut opened = self.opened_lsp_docs.lock().await;
        if !opened.contains(resolved) {
            let loaded = load_text_file(resolved)?;
            client.did_open(resolved, lang, &loaded.content)?;
            opened.insert(resolved.to_path_buf());
        }

        Ok(client)
    }

    async fn exec_lsp_definition(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .context("missing integer 'line' argument")? as u32;
        let column = args
            .get("column")
            .and_then(Value::as_u64)
            .context("missing integer 'column' argument")? as u32;

        let resolved = self.resolve_workspace_path(path_str, true)?;
        let client = self.ensure_lsp_client_and_open(&resolved).await?;
        let links = client
            .definition(&resolved, Position { line, character: column })
            .await?;

        if links.is_empty() {
            return Ok("No definition found.".to_string());
        }
        let mut out = String::new();
        for link in links {
            let target_path = tylos_lsp::uri_to_path(&link.target_uri)
                .map(|p| self.rel_display(&p))
                .unwrap_or_else(|| link.target_uri.as_str().to_string());
            let r = link.target_selection_range;
            out.push_str(&format!(
                "{target_path}:{}:{}\n",
                r.start.line + 1,
                r.start.character + 1
            ));
        }
        Ok(out)
    }

    async fn exec_lsp_references(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .context("missing integer 'line' argument")? as u32;
        let column = args
            .get("column")
            .and_then(Value::as_u64)
            .context("missing integer 'column' argument")? as u32;

        let resolved = self.resolve_workspace_path(path_str, true)?;
        let client = self.ensure_lsp_client_and_open(&resolved).await?;
        let locs = client
            .references(&resolved, Position { line, character: column })
            .await?;

        if locs.is_empty() {
            return Ok("No references found.".to_string());
        }
        let mut out = String::new();
        for loc in locs {
            let target_path = tylos_lsp::uri_to_path(&loc.uri)
                .map(|p| self.rel_display(&p))
                .unwrap_or_else(|| loc.uri.as_str().to_string());
            out.push_str(&format!(
                "{target_path}:{}:{}\n",
                loc.range.start.line + 1,
                loc.range.start.character + 1
            ));
        }
        Ok(out)
    }

    async fn exec_lsp_diagnostics(&self, args: Value) -> Result<String> {
        let Some(cache) = &self.diagnostics_cache else {
            return Ok("LSP diagnostics cache is not active.".to_string());
        };

        let target_path = if let Some(p) = args.get("path").and_then(Value::as_str) {
            Some(self.resolve_workspace_path(p, true)?)
        } else {
            None
        };

        // Cold-start fix: if a specific file was requested and has no cached diagnostics yet,
        // ensure its language server is started and the document is opened, then give LSP
        // a brief window to publish initial diagnostics.
        if let Some(ref target) = target_path {
            let needs_cold_start = cache
                .read()
                .map(|g| !g.contains_key(target))
                .unwrap_or(false);
            if needs_cold_start && self.ensure_lsp_client_and_open(target).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        let guard = cache
            .read()
            .map_err(|_| anyhow::anyhow!("diagnostics cache lock poisoned"))?;

        let mut lines = Vec::new();
        if let Some(target) = target_path {
            let diags = guard
                .get(&target)
                .or_else(|| {
                    guard.iter().find_map(|(k, v)| {
                        let kc = dunce_canonicalize(k);
                        if kc == target
                            || kc
                                .to_string_lossy()
                                .eq_ignore_ascii_case(&target.to_string_lossy())
                        {
                            Some(v)
                        } else {
                            None
                        }
                    })
                });
            if let Some(list) = diags {
                for d in list {
                    lines.push(format_diagnostic(&self.rel_display(&target), d));
                }
            }
        } else {
            for (path, list) in guard.iter() {
                let display = self.rel_display(path);
                for d in list {
                    lines.push(format_diagnostic(&display, d));
                }
            }
        }

        if lines.is_empty() {
            Ok("No diagnostics reported.".to_string())
        } else {
            Ok(lines.join("\n"))
        }
    }

    async fn exec_run_command(&self, args: Value) -> Result<String> {
        let raw_command = required_str(&args, "command")?;
        let raw_args: Vec<String> = args
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let background = args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 300);
        let wait_ms = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(2500)
            .clamp(200, 15_000);
        let cmd_cwd = if let Some(cwd_arg) = args.get("cwd").and_then(Value::as_str) {
            self.resolve_workspace_path(cwd_arg, true)?
        } else {
            self.workspace_root.clone()
        };

        let display_cmd = if raw_args.is_empty() {
            raw_command.to_string()
        } else {
            format!("{raw_command} {}", raw_args.join(" "))
        };
        let (program, cmd_args) = prepare_terminal_command(raw_command, raw_args);

        let seq = TEMP_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_log = std::env::temp_dir().join(format!(
            "tylos_tool_cmd_{}_{}.log",
            std::process::id(),
            seq
        ));

        let opts = TerminalSpawnOptions {
            session_id: None,
            log_path_override: Some(temp_log.clone()),
            cwd: cmd_cwd.clone(),
            program,
            args: cmd_args,
            env: Vec::new(),
            env_remove: crate::sandbox::sensitive_env_vars_to_strip()
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            rows: 32,
            cols: 120,
            prompt_patterns: Vec::new(),
        };

        let (session, _rx) = TerminalSession::spawn_command(opts)?;
        let job_id = tylos_terminal::AgentJobRegistry::global().register_job(
            tylos_terminal::RegisterAgentJob {
                job_id: None,
                task_id: self.task_id.clone(),
                command: display_cmd.clone(),
                cwd: cmd_cwd,
                source: "native".to_string(),
                is_background: background,
                session: Arc::clone(&session),
                log_path: Some(temp_log.clone()),
            },
        );

        let mut status_rx = session.subscribe_status();
        let wait_fut = async {
            while let Some(ev) = status_rx.next().await {
                if ev.status == TerminalStatus::Exited {
                    return ev.exit_code;
                }
            }
            session.exit_code()
        };

        if background {
            match tokio::time::timeout(Duration::from_millis(wait_ms), wait_fut).await {
                Ok(code) => {
                    let output = tylos_terminal::AgentJobRegistry::global()
                        .read_output(&job_id, 200)
                        .unwrap_or_default();
                    let urls = tylos_terminal::detect_localhost_urls(&output);
                    let url_note = if urls.is_empty() {
                        String::new()
                    } else {
                        format!("\nDetected URLs: {}", urls.join(", "))
                    };
                    let output = truncate_tool_output_head_tail(&output, MAX_RUN_COMMAND_OUTPUT_BYTES);
                    let code_label = code
                        .or_else(|| session.exit_code())
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    return Ok(format!(
                        "Background job `{job_id}` exited early (exit_code={code_label}){url_note}\n{output}"
                    ));
                }
                Err(_) => {
                    // Still running in background — leave alive in AgentJobRegistry!
                    let output = tylos_terminal::AgentJobRegistry::global()
                        .read_output(&job_id, 120)
                        .unwrap_or_default();
                    let urls = tylos_terminal::detect_localhost_urls(&output);
                    let url_note = if urls.is_empty() {
                        String::new()
                    } else {
                        format!("\nDetected URLs: {}", urls.join(", "))
                    };
                    let output = truncate_tool_output_head_tail(&output, MAX_RUN_COMMAND_OUTPUT_BYTES);
                    return Ok(format!(
                        "Started background job `{job_id}` (still running; inspect via `read_job_output`, interact via `send_job_input`, or stop via `stop_job`).{url_note}\nInitial output:\n{output}"
                    ));
                }
            }
        }

        struct SessionKillGuard(Arc<TerminalSession>);
        impl Drop for SessionKillGuard {
            fn drop(&mut self) {
                self.0.kill();
            }
        }
        let session_guard = SessionKillGuard(Arc::clone(&session));

        let (timed_out, observed_exit_code) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), wait_fut).await {
                Ok(code) => (false, code.or_else(|| session.exit_code())),
                Err(_) => {
                    // Explicitly kill and flush log before reading partial output.
                    session.kill();
                    tylos_terminal::AgentJobRegistry::global().mark_killed(&job_id);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    (true, session.exit_code())
                }
            };

        let mut output = read_persisted_log_from(&temp_log, 1200).unwrap_or_default();
        if output.trim().is_empty() {
            output = session.visible_plain_text();
        }
        let status_label = if timed_out {
            format!("Timed out after {timeout_secs}s (process killed; job_id={job_id}; for long-running servers pass `background: true`)")
        } else {
            match observed_exit_code {
                Some(0) => format!("Completed (exit_code=0, job_id={job_id})"),
                Some(code) => format!("Exited with non-zero status (exit_code={code}, job_id={job_id})"),
                None => format!("Completed ({:?}, exit_code=unknown, job_id={job_id})", session.status()),
            }
        };
        drop(session_guard);

        let output = truncate_tool_output_head_tail(&output, MAX_RUN_COMMAND_OUTPUT_BYTES);

        if output.trim().is_empty() {
            Ok(status_label)
        } else {
            Ok(format!("{status_label}\n{output}"))
        }
    }

    async fn exec_list_jobs(&self) -> Result<String> {
        let jobs = tylos_terminal::AgentJobRegistry::global().list_jobs();
        if jobs.is_empty() {
            return Ok("No tracked agent terminal jobs.".to_string());
        }
        let mut lines = Vec::new();
        for j in jobs {
            let urls = if j.detected_urls.is_empty() {
                String::new()
            } else {
                format!(" | urls: {}", j.detected_urls.join(", "))
            };
            lines.push(format!(
                "- {} [{}] ({}) `{}` in {}{}",
                j.job_id,
                j.status.label(),
                j.source,
                j.command,
                j.cwd.display(),
                urls
            ));
        }
        Ok(lines.join("\n"))
    }

    async fn exec_read_job_output(&self, args: Value) -> Result<String> {
        let job_id = required_str(&args, "job_id")?;
        let tail_lines = args
            .get("tail_lines")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(1, 1000) as usize;
        let reg = tylos_terminal::AgentJobRegistry::global();
        let (info, _) = reg
            .get_job(job_id)
            .ok_or_else(|| anyhow::anyhow!("unknown job_id '{job_id}'"))?;
        let output = reg.read_output(job_id, tail_lines)?;
        let urls = if info.detected_urls.is_empty() {
            String::new()
        } else {
            format!("\nDetected URLs: {}", info.detected_urls.join(", "))
        };
        let truncated = truncate_tool_output_head_tail(&output, MAX_RUN_COMMAND_OUTPUT_BYTES);
        Ok(format!(
            "Job `{}` [{}] — `{}`{}\n{}",
            info.job_id,
            info.status.label(),
            info.command,
            urls,
            truncated
        ))
    }

    async fn exec_send_job_input(&self, args: Value) -> Result<String> {
        let job_id = required_str(&args, "job_id")?;
        let input = required_str(&args, "input")?;
        let append_newline = args
            .get("append_newline")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let payload = if append_newline && !input.ends_with('\n') && !input.ends_with('\r') {
            format!("{input}\r")
        } else {
            input.to_string()
        };
        tylos_terminal::AgentJobRegistry::global().send_input(job_id, &payload)?;
        Ok(format!("Sent {} byte(s) to job `{job_id}`.", payload.len()))
    }

    async fn exec_stop_job(&self, args: Value) -> Result<String> {
        let job_id = required_str(&args, "job_id")?;
        tylos_terminal::AgentJobRegistry::global().stop_job(job_id)?;
        Ok(format!("Stopped job `{job_id}`."))
    }

    async fn exec_git_log(&self, args: Value) -> Result<String> {
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, 100);
        let rel_path = if let Some(p) = args.get("path").and_then(Value::as_str) {
            let resolved = self.resolve_workspace_path(p, true)?;
            Some(self.rel_display(&resolved))
        } else {
            None
        };
        let root = self.workspace_root.clone();
        tokio::task::spawn_blocking(move || -> Result<String> {
            let mut cmd = std::process::Command::new("git");
            cmd.current_dir(&root)
                .args([
                    "log",
                    "-n",
                    &limit.to_string(),
                    "--date=short",
                    "--pretty=format:%h %ad %an — %s",
                ]);
            if let Some(ref p) = rel_path {
                cmd.arg("--").arg(p);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                cmd.creation_flags(0x0800_0000);
            }
            let out = cmd.output().context("failed to run git log")?;
            if !out.status.success() {
                bail!(
                    "git log failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                Ok("No git commits found.".to_string())
            } else {
                Ok(text)
            }
        })
        .await
        .context("git_log task panicked")?
    }

    async fn exec_git_blame(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let resolved = self.resolve_workspace_path(path_str, true)?;
        let rel = self.rel_display(&resolved);
        let start_line = args
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|v| v.max(1));
        let end_line = args
            .get("end_line")
            .and_then(Value::as_u64)
            .map(|v| v.max(1));
        let root = self.workspace_root.clone();
        tokio::task::spawn_blocking(move || -> Result<String> {
            let mut cmd = std::process::Command::new("git");
            cmd.current_dir(&root).args(["blame", "--date=short"]);
            if let Some(s) = start_line {
                let e = end_line.unwrap_or(s + 40).max(s);
                cmd.args(["-L", &format!("{s},{e}")]);
            }
            cmd.arg("--").arg(&rel);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                cmd.creation_flags(0x0800_0000);
            }
            let out = cmd.output().context("failed to run git blame")?;
            if !out.status.success() {
                bail!(
                    "git blame failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            Ok(truncate_tool_output_head_tail(
                &text,
                MAX_READ_FILE_OUTPUT_BYTES,
            ))
        })
        .await
        .context("git_blame task panicked")?
    }

    async fn exec_git_commit(&self, args: Value) -> Result<String> {
        let message = required_str(&args, "message")?.to_string();
        let stage_all_flag = args
            .get("stage_all")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let root = self.workspace_root.clone();
        tokio::task::spawn_blocking(move || -> Result<String> {
            if stage_all_flag {
                tylos_git::stage_all_safe_for_agent(&root)?;
            }
            let sha = tylos_git::commit(&root, &message)?;
            Ok(format!("Committed changes as `{sha}`."))
        })
        .await
        .context("git_commit task panicked")?
    }

    async fn exec_lsp_hover(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .context("missing integer 'line' argument")? as u32;
        let column = args
            .get("column")
            .and_then(Value::as_u64)
            .context("missing integer 'column' argument")? as u32;
        let resolved = self.resolve_workspace_path(path_str, true)?;
        let client = self.ensure_lsp_client_and_open(&resolved).await?;
        let hover = client
            .hover(&resolved, Position { line, character: column })
            .await?;
        let Some(h) = hover else {
            return Ok("No hover information available at this position.".to_string());
        };
        let text = format_lsp_hover_contents(&h.contents);
        if text.trim().is_empty() {
            Ok("No hover information available at this position.".to_string())
        } else {
            Ok(text)
        }
    }

    async fn exec_lsp_rename(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .context("missing integer 'line' argument")? as u32;
        let column = args
            .get("column")
            .and_then(Value::as_u64)
            .context("missing integer 'column' argument")? as u32;
        let new_name = required_str(&args, "new_name")?.to_string();
        let resolved = self.resolve_workspace_path(path_str, true)?;
        let client = self.ensure_lsp_client_and_open(&resolved).await?;
        let edit_opt = client
            .rename(&resolved, Position { line, character: column }, new_name.clone())
            .await?;
        let Some(ws_edit) = edit_opt else {
            return Ok("LSP returned no rename edits.".to_string());
        };
        let mut touched = Vec::new();
        let mut by_file: HashMap<PathBuf, Vec<lsp_types::TextEdit>> = HashMap::new();
        if let Some(changes) = ws_edit.changes {
            for (uri, edits) in changes {
                if let Some(p) = tylos_lsp::uri_to_path(&uri) {
                    by_file.entry(p).or_default().extend(edits);
                }
            }
        }
        if let Some(lsp_types::DocumentChanges::Edits(doc_edits)) = ws_edit.document_changes {
            for de in doc_edits {
                if let Some(p) = tylos_lsp::uri_to_path(&de.text_document.uri) {
                    for edit in de.edits {
                        match edit {
                            lsp_types::OneOf::Left(te) => by_file.entry(p.clone()).or_default().push(te),
                            lsp_types::OneOf::Right(ate) => {
                                by_file.entry(p.clone()).or_default().push(ate.text_edit)
                            }
                        }
                    }
                }
            }
        }
        for (file_path, edits) in by_file {
            let safe_path = self.resolve_workspace_path(&file_path.to_string_lossy(), true)?;
            if crate::sandbox::is_protected_write_path(&self.rel_display(&safe_path)) {
                bail!("Refused LSP rename touching protected file '{}'", safe_path.display());
            }
            let loaded = load_text_file(&safe_path)?;
            let updated = apply_lsp_text_edits(&loaded.content, &edits);
            save_text_file(&safe_path, &updated, loaded.line_ending)?;
            self.notify_lsp_file_updated(&safe_path, &updated).await;
            touched.push(self.rel_display(&safe_path));
        }
        if touched.is_empty() {
            Ok("LSP rename produced no file modifications.".to_string())
        } else {
            touched.sort();
            Ok(format!(
                "Renamed symbol to `{new_name}` across {} file(s): {}",
                touched.len(),
                touched.join(", ")
            ))
        }
    }

    async fn exec_lsp_format(&self, args: Value) -> Result<String> {
        let path_str = required_str(&args, "path")?;
        let resolved = self.resolve_workspace_path(path_str, true)?;
        let client = self.ensure_lsp_client_and_open(&resolved).await?;
        let edits = client.format_document(&resolved, 4, true).await?;
        if edits.is_empty() {
            return Ok(format!("'{}' is already formatted.", self.rel_display(&resolved)));
        }
        let loaded = load_text_file(&resolved)?;
        let updated = apply_lsp_text_edits(&loaded.content, &edits);
        save_text_file(&resolved, &updated, loaded.line_ending)?;
        self.notify_lsp_file_updated(&resolved, &updated).await;
        Ok(format!(
            "Formatted '{}' ({} LSP edit(s) applied).",
            self.rel_display(&resolved),
            edits.len()
        ))
    }

    async fn exec_save_memory(&self, args: Value) -> Result<String> {
        let content = required_str(&args, "content")?;
        let scope = args.get("scope").and_then(Value::as_str).unwrap_or("project");
        let path = append_memory_entry(&self.workspace_root, scope, content)?;
        Ok(format!("Saved persistent {scope} memory to '{}'.", path.display()))
    }

    async fn exec_search_memory(&self, args: Value) -> Result<String> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let hits = search_memories(&self.workspace_root, query);
        if hits.is_empty() {
            return Ok("No matching persistent memories found.".to_string());
        }
        let lines: Vec<String> = hits
            .into_iter()
            .take(50)
            .map(|(scope, line)| format!("[{scope}] {line}"))
            .collect();
        Ok(lines.join("\n"))
    }

    async fn exec_list_memories(&self) -> Result<String> {
        let mems = read_memories(&self.workspace_root);
        if mems.is_empty() {
            return Ok("No persistent memory files exist yet (.tylos/MEMORY.md or ~/.tylos/MEMORY.md).".to_string());
        }
        let mut out = String::new();
        for (scope, path, text) in mems {
            out.push_str(&format!("## {scope} ({})\n{}\n\n", path.display(), text.trim()));
        }
        Ok(truncate_tool_output_head_tail(
            &out,
            MAX_READ_FILE_OUTPUT_BYTES,
        ))
    }

    async fn exec_spawn_subagent(&self, args: Value) -> Result<String> {
        let prompt = required_str(&args, "prompt")?.to_string();
        let max_turns = args
            .get("max_turns")
            .and_then(Value::as_u64)
            .unwrap_or(6)
            .clamp(1, 12) as usize;
        let Some(provider) = self.subagent_provider.clone() else {
            bail!("spawn_subagent requires an active Native AI provider configuration");
        };

        // Isolated read-only child workspace tools (no subagent_provider => prevents nested fork-bombs).
        let child_tools = BuiltinWorkspaceTools::new(
            self.workspace_root.clone(),
            self.lsp_manager.clone(),
            self.diagnostics_cache.clone(),
            Arc::new(Mutex::new(HashSet::new())),
        )
        .with_extra_roots(self.extra_write_roots.clone(), self.extra_read_roots.clone());

        let ws_display = self.workspace_root.display().to_string();
        let parent_cancel = self
            .parent_cancel_slot
            .as_ref()
            .and_then(|s| s.read().ok().map(|g| g.clone()));
        let child_handle = tokio::spawn(async move {
            let cancel = AgentCancellation::new();
            if let Some(parent) = parent_cancel {
                if parent.is_cancelled() {
                    cancel.cancel();
                } else {
                    let child_clone = cancel.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = parent.cancelled() => child_clone.cancel(),
                            _ = child_clone.cancelled() => {}
                        }
                    });
                }
            }
            let cfg = AgentLoopConfig {
                max_turns,
                permission_policy: PermissionPolicyConfig {
                    mode: tylos_workspace::PermissionPolicyMode::Strict,
                    ..Default::default()
                },
                workspace_root: None,
                ..Default::default()
            };
            let initial = vec![
                ChatMessage::system(format!(
                    "You are a focused read-only research subagent inside workspace '{ws_display}'. Inspect code, search symbols, read files, and return a concise, verified answer with exact file paths and line numbers."
                )),
                ChatMessage::user(prompt),
            ];
            run_agent_loop(&provider, initial, &child_tools, &DenyAllGate, &cancel, &cfg, |_| {})
                .await
        });

        let result = child_handle
            .await
            .context("subagent task panicked")??;
        let text = result.final_text.trim();
        if text.is_empty() {
            Ok(format!("Subagent finished in {} turn(s) with no final text.", result.turns_executed))
        } else {
            Ok(truncate_tool_output_head_tail(
                text,
                MAX_READ_FILE_OUTPUT_BYTES,
            ))
        }
    }

    fn rel_display(&self, path: &Path) -> String {
        let canon = dunce_canonicalize(path);
        canon
            .strip_prefix(&self.canonical_root)
            .unwrap_or(&canon)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

impl ToolExecutor for BuiltinWorkspaceTools {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "read_file".to_string(),
                description: "Read a UTF-8 text file inside the workspace (optional 1-based start_line and end_line).".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" }
                    },
                    "required": ["path"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "write_file".to_string(),
                description: "Create or overwrite a UTF-8 file inside the workspace.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "edit_file".to_string(),
                description: "Replace exact text inside an existing workspace file.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_text": { "type": "string" },
                        "new_text": { "type": "string" },
                        "replace_all": { "type": "boolean" }
                    },
                    "required": ["path", "old_text", "new_text"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "search_text".to_string(),
                description: "Search for text or regex across workspace files.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "case_sensitive": { "type": "boolean" },
                        "use_regex": { "type": "boolean" },
                        "whole_word": { "type": "boolean" },
                        "include_glob": { "type": "string" },
                        "exclude_glob": { "type": "string" },
                        "max_results": { "type": "integer" }
                    },
                    "required": ["query"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "find_files".to_string(),
                description: "Fuzzy-search workspace file paths.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "git_status".to_string(),
                description: "Inspect git branch, ahead/behind, staged, and unstaged files.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "git_diff".to_string(),
                description: "Get unified git diff for a specific file or the whole workspace (omit path for whole workspace).".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "staged": { "type": "boolean" },
                        "untracked": { "type": "boolean" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "list_dir".to_string(),
                description: "List files and subdirectories inside a workspace directory.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "delete_file".to_string(),
                description: "Delete a file or directory inside the workspace.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    },
                    "required": ["path"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "move_file".to_string(),
                description: "Move or rename a file inside the workspace.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "from": { "type": "string" },
                        "to": { "type": "string" }
                    },
                    "required": ["from", "to"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "batch_edit".to_string(),
                description: "Apply multiple exact text replacements across one or more workspace files.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string" },
                                    "old_text": { "type": "string" },
                                    "new_text": { "type": "string" },
                                    "replace_all": { "type": "boolean" }
                                },
                                "required": ["path", "old_text", "new_text"]
                            }
                        }
                    },
                    "required": ["edits"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "apply_patch".to_string(),
                description: "Apply a unified diff patch (@@ hunks) to an existing workspace file.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "patch": { "type": "string" }
                    },
                    "required": ["path", "patch"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "symbol_outline".to_string(),
                description: "Extract function, struct, class, trait, and method outline symbols for a file.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    },
                    "required": ["path"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "workspace_symbols".to_string(),
                description: "Fuzzy-search functions, structs, classes, and interfaces across the workspace.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "web_fetch".to_string(),
                description: "Fetch documentation or reference content from an HTTP/HTTPS URL.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "url": { "type": "string" }
                    },
                    "required": ["url"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "todo_plan".to_string(),
                description: "Publish or update the structured implementation checklist for this task.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "steps": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": { "type": "string" },
                                    "status": { "type": "string" }
                                },
                                "required": ["title", "status"]
                            }
                        }
                    },
                    "required": ["steps"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "create_artifact".to_string(),
                description: "Save a structured Markdown artifact (plan, walkthrough, verification report, or note).".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "kind": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["title", "content"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "lsp_definition".to_string(),
                description: "Query LSP go-to-definition at a 0-based line and column.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "column": { "type": "integer" }
                    },
                    "required": ["path", "line", "column"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "lsp_references".to_string(),
                description: "Query LSP symbol references at a 0-based line and column.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "column": { "type": "integer" }
                    },
                    "required": ["path", "line", "column"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "lsp_diagnostics".to_string(),
                description: "Read cached LSP diagnostics for a file or all workspace files.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "run_command".to_string(),
                description: "Run a shell/terminal command inside the workspace. Set `background: true` for long-running dev servers or watchers so they keep running as managed jobs.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "args": { "type": "array", "items": { "type": "string" } },
                        "cwd": { "type": "string" },
                        "timeout_secs": { "type": "integer" },
                        "background": { "type": "boolean" },
                        "wait_ms": { "type": "integer" }
                    },
                    "required": ["command"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "list_jobs".to_string(),
                description: "List running and recent background/foreground terminal jobs and their detected localhost URLs.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "read_job_output".to_string(),
                description: "Read the latest terminal output, exit status, and detected localhost URLs of a managed job.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string" },
                        "tail_lines": { "type": "integer" }
                    },
                    "required": ["job_id"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "send_job_input".to_string(),
                description: "Send stdin keystrokes or a line of text to a running background terminal job.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string" },
                        "input": { "type": "string" },
                        "append_newline": { "type": "boolean" }
                    },
                    "required": ["job_id", "input"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "stop_job".to_string(),
                description: "Stop a running background terminal job and terminate its process tree.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string" }
                    },
                    "required": ["job_id"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "git_log".to_string(),
                description: "View recent git commit history for the workspace or a specific file.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer" },
                        "path": { "type": "string" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "git_blame".to_string(),
                description: "Inspect git blame annotations for a file (optional 1-based start_line and end_line).".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" }
                    },
                    "required": ["path"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "git_commit".to_string(),
                description: "Safely stage workspace changes (excluding untracked .env secrets) and create a git commit.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "message": { "type": "string" },
                        "stage_all": { "type": "boolean" }
                    },
                    "required": ["message"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "lsp_hover".to_string(),
                description: "Query LSP hover type signature and documentation at a 0-based line and column.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "column": { "type": "integer" }
                    },
                    "required": ["path", "line", "column"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "lsp_rename".to_string(),
                description: "Perform a workspace-wide semantic LSP symbol rename at a 0-based line and column.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "column": { "type": "integer" },
                        "new_name": { "type": "string" }
                    },
                    "required": ["path", "line", "column", "new_name"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "lsp_format".to_string(),
                description: "Format a workspace file using its configured Language Server.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" }
                    },
                    "required": ["path"]
                }),
                requires_approval: true,
            },
            ToolDefinition {
                name: "save_memory".to_string(),
                description: "Persist a reusable project or global fact/convention into .tylos/MEMORY.md (scope: 'project' or 'global').".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "content": { "type": "string" },
                        "scope": { "type": "string" }
                    },
                    "required": ["content"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "search_memory".to_string(),
                description: "Search persisted project and global agent memories.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" }
                    }
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "list_memories".to_string(),
                description: "List all persisted project (.tylos/MEMORY.md) and global (~/.tylos/MEMORY.md) memories.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "spawn_subagent".to_string(),
                description: "Delegate a focused read-only codebase research or analysis question to an isolated subagent.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string" },
                        "max_turns": { "type": "integer" }
                    },
                    "required": ["prompt"]
                }),
                requires_approval: false,
            },
            ToolDefinition {
                name: "search_past_sessions".to_string(),
                description: "Full-text search across past local AI agent sessions (Antigravity, Cursor, Codex, Claude Code, OpenCode) to recall earlier fixes, plans, or decisions.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Keywords or error phrase to search for" },
                        "limit": { "type": "integer", "description": "Maximum sessions to return (default 6)" }
                    },
                    "required": ["query"]
                }),
                requires_approval: false,
            },
        ]
    }

    fn has_tool(&self, name: &str) -> bool {
        matches!(
            name,
            "read_file"
                | "write_file"
                | "edit_file"
                | "search_text"
                | "find_files"
                | "git_status"
                | "git_diff"
                | "list_dir"
                | "delete_file"
                | "move_file"
                | "batch_edit"
                | "apply_patch"
                | "symbol_outline"
                | "workspace_symbols"
                | "web_fetch"
                | "todo_plan"
                | "create_artifact"
                | "lsp_definition"
                | "lsp_references"
                | "lsp_diagnostics"
                | "run_command"
                | "list_jobs"
                | "read_job_output"
                | "send_job_input"
                | "stop_job"
                | "git_log"
                | "git_blame"
                | "git_commit"
                | "lsp_hover"
                | "lsp_rename"
                | "lsp_format"
                | "save_memory"
                | "search_memory"
                | "list_memories"
                | "spawn_subagent"
                | "search_past_sessions"
        )
    }

    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            match name {
                "read_file" => self.exec_read_file(args).await,
                "write_file" => self.exec_write_file(args).await,
                "edit_file" => self.exec_edit_file(args).await,
                "search_text" => self.exec_search_text(args).await,
                "find_files" => self.exec_find_files(args).await,
                "git_status" => self.exec_git_status().await,
                "git_diff" => self.exec_git_diff(args).await,
                "list_dir" => self.exec_list_dir(args).await,
                "delete_file" => self.exec_delete_file(args).await,
                "move_file" => self.exec_move_file(args).await,
                "batch_edit" => self.exec_batch_edit(args).await,
                "apply_patch" => self.exec_apply_patch(args).await,
                "symbol_outline" => self.exec_symbol_outline(args).await,
                "workspace_symbols" => self.exec_workspace_symbols(args).await,
                "web_fetch" => self.exec_web_fetch(args).await,
                "todo_plan" => self.exec_todo_plan(args).await,
                "create_artifact" => self.exec_create_artifact(args).await,
                "lsp_definition" => self.exec_lsp_definition(args).await,
                "lsp_references" => self.exec_lsp_references(args).await,
                "lsp_diagnostics" => self.exec_lsp_diagnostics(args).await,
                "run_command" => self.exec_run_command(args).await,
                "list_jobs" => self.exec_list_jobs().await,
                "read_job_output" => self.exec_read_job_output(args).await,
                "send_job_input" => self.exec_send_job_input(args).await,
                "stop_job" => self.exec_stop_job(args).await,
                "git_log" => self.exec_git_log(args).await,
                "git_blame" => self.exec_git_blame(args).await,
                "git_commit" => self.exec_git_commit(args).await,
                "lsp_hover" => self.exec_lsp_hover(args).await,
                "lsp_rename" => self.exec_lsp_rename(args).await,
                "lsp_format" => self.exec_lsp_format(args).await,
                "save_memory" => self.exec_save_memory(args).await,
                "search_memory" => self.exec_search_memory(args).await,
                "list_memories" => self.exec_list_memories().await,
                "spawn_subagent" => self.exec_spawn_subagent(args).await,
                "search_past_sessions" => {
                    let query = args
                        .get("query")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if query.is_empty() {
                        bail!("search_past_sessions requires a non-empty `query` string");
                    }
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|n| n.clamp(1, 20) as usize)
                        .unwrap_or(6);
                    if let Some(ref f) = self.session_search_fn {
                        let f_clone = Arc::clone(f);
                        let q = query.to_string();
                        let res = tokio::task::spawn_blocking(move || f_clone(&q, limit))
                            .await
                            .unwrap_or_else(|e| format!("session search task failed: {e}"));
                        Ok(res)
                    } else {
                        Ok("Session search index is not connected in this runtime.".to_string())
                    }
                }
                _ => bail!("unknown builtin workspace tool: {name}"),
            }
        })
    }
}

/// Combines built-in workspace tools with one or more external executors (e.g., MCP servers).
pub struct CompositeToolExecutor {
    executors: Vec<Arc<dyn ToolExecutor>>,
}

impl CompositeToolExecutor {
    pub fn new(executors: Vec<Arc<dyn ToolExecutor>>) -> Self {
        Self { executors }
    }

    pub fn with_builtin_and_external(
        builtin: Arc<BuiltinWorkspaceTools>,
        external: Vec<Arc<dyn ToolExecutor>>,
    ) -> Self {
        let mut executors: Vec<Arc<dyn ToolExecutor>> = Vec::with_capacity(1 + external.len());
        executors.push(builtin);
        executors.extend(external);
        Self { executors }
    }

    pub fn add_executor(&mut self, executor: Arc<dyn ToolExecutor>) {
        self.executors.push(executor);
    }
}

impl ToolExecutor for CompositeToolExecutor {
    fn list_tools(&self) -> Vec<ToolDefinition> {
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        for exec in &self.executors {
            for def in exec.list_tools() {
                if seen.insert(def.name.clone()) {
                    all.push(def);
                }
            }
        }
        all
    }

    fn has_tool(&self, name: &str) -> bool {
        self.executors.iter().any(|exec| exec.has_tool(name))
    }

    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            for exec in &self.executors {
                if exec.has_tool(name) {
                    return exec.execute(name, args).await;
                }
            }
            bail!("tool '{name}' not found in any registered ToolExecutor")
        })
    }
}

/// Incremental event emitted by [`run_agent_loop`] for live UI/daemon streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLoopEvent {
    ThinkingDelta(String),
    TextDelta(String),
    ToolCallStarted {
        id: String,
        name: String,
        arguments_json: String,
    },
    ToolCallApprovalRequired {
        id: String,
        name: String,
        arguments_json: String,
    },
    ToolCallFinished {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    TurnComplete {
        turn: usize,
        input_tokens: u64,
        output_tokens: u64,
    },
    UsageUpdated {
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        estimated_cost_micros_usd: u64,
    },
    PlanUpdated(Vec<PlanStep>),
    ArtifactCreated(TaskArtifact),
    ContextCompacted {
        removed_messages: usize,
        estimated_tokens: usize,
    },
    Error(String),
}

/// Estimates token count across a conversation history (~3.7 chars/token + message overhead).
pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|m| {
            let mut chars = m.content.len();
            for tc in &m.tool_calls {
                chars += tc.name.len() + tc.arguments_json.len() + 16;
            }
            (chars / 4) + 12
        })
        .sum()
}

fn deterministic_compaction_bullets(middle: &[ChatMessage]) -> String {
    let mut bullets = Vec::new();
    for m in middle {
        match m.role {
            ChatRole::User => {
                let first: String = m.content.lines().next().unwrap_or("").chars().take(120).collect();
                bullets.push(format!("- User: {first}"));
            }
            ChatRole::Assistant => {
                if !m.tool_calls.is_empty() {
                    let names: Vec<&str> = m.tool_calls.iter().map(|t| t.name.as_str()).collect();
                    bullets.push(format!("- Assistant called tools: {}", names.join(", ")));
                } else if !m.content.trim().is_empty() {
                    let first: String = m.content.lines().next().unwrap_or("").chars().take(120).collect();
                    bullets.push(format!("- Assistant: {first}"));
                }
            }
            ChatRole::Tool => {
                let tname = m.tool_name.as_deref().unwrap_or("tool");
                let status = if m.is_error { "error" } else { "ok" };
                bullets.push(format!("- Tool {tname} ({status}, {} B)", m.content.len()));
            }
            ChatRole::System => {
                if m.content.starts_with("[Compacted ") {
                    for line in m.content.lines().skip(1).take(12) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            bullets.push(trimmed.to_string());
                        }
                    }
                }
            }
        }
    }
    bullets.truncate(30);
    bullets.join("\n")
}

/// Validates a URL against SSRF private/loopback ranges and returns readable text (HTML stripped).
pub async fn fetch_url_readable(url: &str) -> Result<String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!("fetch_url_readable only supports http:// and https:// URLs");
    }
    validate_public_http_url(trimmed)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Tylos-IDE/1.0")
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            if let Err(err) = validate_public_http_url(attempt.url().as_str()) {
                return attempt.error(err);
            }
            attempt.follow()
        }))
        .build()?;
    let resp = client.get(trimmed).send().await?;
    let status = resp.status();
    let is_html = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("html"));
    let raw_body = resp.text().await.unwrap_or_default();
    let body = if is_html || looks_like_html(&raw_body) {
        strip_html_to_readable_text(&raw_body)
    } else {
        raw_body
    };
    Ok(format!("HTTP {status} ({trimmed})\n{body}"))
}

fn validate_public_http_url(raw: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(raw).context("invalid URL")?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("only http:// and https:// URLs are allowed");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL is missing host"))?
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "metadata.google.internal"
    {
        bail!("blocked private/local host '{host}'");
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>()
        && is_non_public_ip(ip)
    {
        bail!("blocked non-public IP address '{ip}'");
    }
    Ok(())
}

fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                // Carrier-grade NAT 100.64.0.0/10
                || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
        }
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7
                || (seg0 & 0xfe00) == 0xfc00
                // Link-local fe80::/10
                || (seg0 & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| is_non_public_ip(std::net::IpAddr::V4(v4)))
        }
    }
}

fn looks_like_html(body: &str) -> bool {
    let head: String = body.chars().take(512).collect::<String>().to_ascii_lowercase();
    head.contains("<!doctype html") || head.contains("<html") || head.contains("<body")
}

/// Converts raw HTML into clean readable plain text by stripping script/style/svg blocks and tags.
pub fn strip_html_to_readable_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Skip `<script>`, `<style>`, `<svg>`, `<noscript>` blocks completely.
            let rem_lower = &lower[i..];
            let skip_tag = if rem_lower.starts_with("<script") {
                Some("</script>")
            } else if rem_lower.starts_with("<style") {
                Some("</style>")
            } else if rem_lower.starts_with("<svg") {
                Some("</svg>")
            } else if rem_lower.starts_with("<noscript") {
                Some("</noscript>")
            } else if rem_lower.starts_with("<!--") {
                Some("-->")
            } else {
                None
            };
            if let Some(close_tok) = skip_tag {
                if let Some(rel_end) = rem_lower.find(close_tok) {
                    i += rel_end + close_tok.len();
                    continue;
                } else {
                    break;
                }
            }

            // Emit newline for common block/line-break tags.
            if rem_lower.starts_with("<br")
                || rem_lower.starts_with("</p")
                || rem_lower.starts_with("</div")
                || rem_lower.starts_with("</li")
                || rem_lower.starts_with("</tr")
                || rem_lower.starts_with("</h1")
                || rem_lower.starts_with("</h2")
                || rem_lower.starts_with("</h3")
                || rem_lower.starts_with("</h4")
                || rem_lower.starts_with("</section")
                || rem_lower.starts_with("</article")
                || rem_lower.starts_with("</pre")
            {
                out.push('\n');
            }
            if let Some(gt) = lower_bytes[i..].iter().position(|&b| b == b'>') {
                i += gt + 1;
                continue;
            } else {
                break;
            }
        }
        // Advance one UTF-8 char
        let ch = html[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");

    let mut clean_lines = Vec::new();
    let mut prev_blank = false;
    for line in decoded.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if !prev_blank && !clean_lines.is_empty() {
                clean_lines.push(String::new());
            }
            prev_blank = true;
        } else {
            clean_lines.push(collapsed);
            prev_blank = false;
        }
    }
    clean_lines.join("\n").trim().to_string()
}

/// Compacts conversation history when estimated tokens exceed 80% of `max_context_tokens`.
/// Preserves the System prompt, initial User message, and the most recent 6 messages while
/// collapsing older middle turns/tool outputs into a concise chronological summary.
pub fn compact_conversation_history(
    messages: &mut Vec<ChatMessage>,
    max_context_tokens: usize,
) -> Option<(usize, usize)> {
    let threshold = (max_context_tokens.saturating_mul(4)) / 5;
    if threshold == 0 || estimate_messages_tokens(messages) <= threshold || messages.len() <= 8 {
        return None;
    }

    let head_keep = if messages.first().is_some_and(|m| m.role == ChatRole::System) {
        2.min(messages.len())
    } else {
        1.min(messages.len())
    };
    let tail_keep = 6usize;
    if messages.len() <= head_keep + tail_keep {
        return None;
    }

    // Ensure tail never starts on a stray Tool message (would orphan its assistant tool_call).
    let mut split_tail = messages.len() - tail_keep;
    while split_tail > head_keep && messages[split_tail].role == ChatRole::Tool {
        split_tail -= 1;
    }
    if split_tail <= head_keep + 1 {
        return None;
    }

    let middle: Vec<ChatMessage> = messages.drain(head_keep..split_tail).collect();
    let removed = middle.len();
    let bullets = deterministic_compaction_bullets(&middle);
    let summary_msg = ChatMessage::system(format!(
        "[Compacted {removed} earlier messages to stay within context budget]\n{bullets}"
    ));
    messages.insert(head_keep, summary_msg);
    let new_est = estimate_messages_tokens(messages);
    Some((removed, new_est))
}

/// Semantic LLM-assisted conversation compaction that summarizes drained middle turns
/// (preserving decisions, modified file paths, and open work), falling back cleanly to
/// deterministic compaction if the LLM call fails or times out.
pub async fn compact_conversation_with_llm(
    provider: &LlmProviderConfig,
    messages: &mut Vec<ChatMessage>,
    max_context_tokens: usize,
    sidecar: Option<&ManagedSidecar>,
    hardware: Option<&HardwareProfile>,
) -> Option<(usize, usize)> {
    let threshold = (max_context_tokens.saturating_mul(4)) / 5;
    if threshold == 0 || estimate_messages_tokens(messages) <= threshold || messages.len() <= 8 {
        return None;
    }
    let head_keep = if messages.first().is_some_and(|m| m.role == ChatRole::System) {
        2.min(messages.len())
    } else {
        1.min(messages.len())
    };
    let tail_keep = 6usize;
    if messages.len() <= head_keep + tail_keep {
        return None;
    }
    let mut split_tail = messages.len() - tail_keep;
    while split_tail > head_keep && messages[split_tail].role == ChatRole::Tool {
        split_tail -= 1;
    }
    if split_tail <= head_keep + 1 {
        return None;
    }

    let middle: Vec<ChatMessage> = messages.drain(head_keep..split_tail).collect();
    let removed = middle.len();

    let mut transcript = String::new();
    for m in &middle {
        let role_lbl = match m.role {
            ChatRole::System => "System",
            ChatRole::User => "User",
            ChatRole::Assistant => "Assistant",
            ChatRole::Tool => m.tool_name.as_deref().unwrap_or("Tool"),
        };
        let snippet: String = m.content.chars().take(600).collect();
        if !snippet.trim().is_empty() {
            transcript.push_str(&format!("[{role_lbl}]: {}\n", snippet.trim()));
        } else if !m.tool_calls.is_empty() {
            let names: Vec<&str> = m.tool_calls.iter().map(|t| t.name.as_str()).collect();
            transcript.push_str(&format!("[Assistant tools]: {}\n", names.join(", ")));
        }
        if transcript.len() > 20_000 {
            break;
        }
    }

    let summary_prompt = vec![
        ChatMessage::system(
            "Summarize the following earlier coding session turns into a dense, factual handoff note (max 15 bullet points). Preserve exact file paths, architecture decisions, test results, and pending tasks. Do not invent facts.",
        ),
        ChatMessage::user(transcript),
    ];

    let llm_summary = tokio::time::timeout(
        Duration::from_secs(15),
        stream_llm_chat(provider, &summary_prompt, &[], sidecar, hardware, |_| {}),
    )
    .await
    .ok()
    .and_then(|res| res.ok())
    .map(|c| c.text.trim().to_string())
    .filter(|s| !s.is_empty());

    let summary_msg = match llm_summary {
        Some(text) => ChatMessage::system(format!(
            "[Compacted {removed} earlier messages via LLM summary]\n{text}"
        )),
        None => ChatMessage::system(format!(
            "[Compacted {removed} earlier messages to stay within context budget]\n{}",
            deterministic_compaction_bullets(&middle)
        )),
    };
    messages.insert(head_keep, summary_msg);
    let new_est = estimate_messages_tokens(messages);
    Some((removed, new_est))
}

fn execution_mode_denial(mode_raw: &str, tool_name: &str) -> Option<String> {
    let mode = mode_raw.trim().to_ascii_lowercase();
    let is_mutating = matches!(
        tool_name,
        "write_file"
            | "edit_file"
            | "batch_edit"
            | "apply_patch"
            | "delete_file"
            | "move_file"
            | "run_command"
            | "git_commit"
            | "lsp_rename"
            | "lsp_format"
    );
    if mode == "plan" && is_mutating {
        return Some(format!(
            "Tool '{tool_name}' is blocked in Plan mode (read-only planning). Use read/search tools, `todo_plan`, or `create_artifact` to draft your plan, then wait for user approval."
        ));
    }
    if mode == "ask"
        && (is_mutating
            || matches!(
                tool_name,
                "todo_plan" | "create_artifact" | "save_memory"
            ))
    {
        return Some(format!(
            "Tool '{tool_name}' is blocked in Ask mode (read-only Q&A). Answer using read/search tools without modifying files or running commands."
        ));
    }
    None
}

/// Runtime parameters controlling [`run_agent_loop`].
#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    pub max_turns: usize,
    pub max_context_tokens: usize,
    pub enable_parallel_read_tools: bool,
    pub permission_policy: PermissionPolicyConfig,
    pub sidecar: Option<ManagedSidecar>,
    pub hardware: Option<HardwareProfile>,
    /// Optional session-scoped set of tool names previously approved via `AllowAlways`.
    /// When `None`, approvals live only for the current `run_agent_loop` invocation.
    pub always_allowed_tools: Option<Arc<Mutex<HashSet<String>>>>,
    /// Workspace root used to execute `PreToolUse` and `PostToolUse` lifecycle hooks.
    pub workspace_root: Option<PathBuf>,
    /// Optional live interaction mode (`"agent"`, `"plan"`, or `"ask"`).
    /// When set to `"plan"` or `"ask"`, mutating tools are hard-blocked at the executor boundary.
    pub execution_mode: Option<Arc<std::sync::RwLock<String>>>,
    /// Optional live steering queue: messages pushed while the loop is working are injected
    /// right before the next LLM iteration so the user can steer the agent mid-run.
    pub steering_queue: Option<Arc<Mutex<Vec<String>>>>,
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            max_turns: 16,
            max_context_tokens: 120_000,
            enable_parallel_read_tools: true,
            permission_policy: PermissionPolicyConfig::default(),
            sidecar: None,
            hardware: None,
            always_allowed_tools: None,
            workspace_root: None,
            execution_mode: None,
            steering_queue: None,
        }
    }
}

/// Final outcome returned when [`run_agent_loop`] finishes or cancels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLoopResult {
    pub messages: Vec<ChatMessage>,
    pub final_text: String,
    pub turns_executed: usize,
    pub total_input_tokens: u64,
    pub total_cached_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_estimated_cost_micros_usd: u64,
    pub cancelled: bool,
}

/// Executes a bounded multi-turn streaming LLM loop with tool execution, cancellable
/// permission gating, and live event emission.
pub async fn run_agent_loop<F>(
    provider: &LlmProviderConfig,
    initial_messages: Vec<ChatMessage>,
    executor: &dyn ToolExecutor,
    permission_gate: &dyn PermissionGate,
    cancel: &AgentCancellation,
    loop_cfg: &AgentLoopConfig,
    mut on_event: F,
) -> Result<AgentLoopResult>
where
    F: FnMut(AgentLoopEvent),
{
    let tools = executor.list_tools();
    let max_turns = loop_cfg.max_turns.max(1);
    let mut messages = initial_messages;
    let mut final_text = String::new();
    let mut turns_executed = 0usize;
    let mut total_input_tokens = 0u64;
    let mut total_cached_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_estimated_cost_micros_usd = 0u64;
    let mut last_tool_signature: Option<(String, String)> = None;
    let mut consecutive_same_tool = 0usize;
    let mut consecutive_errors = 0usize;
    let always_allowed_tools: Arc<Mutex<HashSet<String>>> = loop_cfg
        .always_allowed_tools
        .clone()
        .unwrap_or_else(|| Arc::new(Mutex::new(HashSet::new())));

    for turn in 0..max_turns {
        if cancel.is_cancelled() {
            return Ok(AgentLoopResult {
                messages,
                final_text,
                turns_executed,
                total_input_tokens,
                total_cached_input_tokens,
                total_output_tokens,
                total_estimated_cost_micros_usd,
                cancelled: true,
            });
        }

        // Drain any live steering instructions queued by the user mid-turn.
        if turn > 0
            && let Some(ref steer_q) = loop_cfg.steering_queue
        {
            let pending: Vec<String> = {
                let mut guard = steer_q.lock().await;
                std::mem::take(&mut *guard)
            };
            if !pending.is_empty() {
                let combined = pending.join("\n\n");
                messages.push(ChatMessage::user(format!(
                    "[Live user steering instruction while you are working]:\n{combined}"
                )));
            }
        }

        if let Some((removed, est)) =
            compact_conversation_history(&mut messages, loop_cfg.max_context_tokens)
        {
            on_event(AgentLoopEvent::ContextCompacted {
                removed_messages: removed,
                estimated_tokens: est,
            });
        }

        let completion: LlmCompletion = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Ok(AgentLoopResult {
                    messages,
                    final_text,
                    turns_executed,
                    total_input_tokens,
                    total_cached_input_tokens,
                    total_output_tokens,
                    total_estimated_cost_micros_usd,
                    cancelled: true,
                });
            }
            res = stream_llm_chat(
                provider,
                &messages,
                &tools,
                loop_cfg.sidecar.as_ref(),
                loop_cfg.hardware.as_ref(),
                |delta| match delta {
                    LlmStreamDelta::Thinking(t) => on_event(AgentLoopEvent::ThinkingDelta(t)),
                    LlmStreamDelta::Text(t) => on_event(AgentLoopEvent::TextDelta(t)),
                    _ => {}
                },
            ) => {
                match res {
                    Ok(c) => c,
                    Err(err) => {
                        if cancel.is_cancelled() {
                            return Ok(AgentLoopResult {
                                messages,
                                final_text,
                                turns_executed,
                                total_input_tokens,
                                total_cached_input_tokens,
                                total_output_tokens,
                                total_estimated_cost_micros_usd,
                                cancelled: true,
                            });
                        }
                        on_event(AgentLoopEvent::Error(err.to_string()));
                        return Err(err);
                    }
                }
            }
        };

        turns_executed = turn + 1;
        total_input_tokens += completion.input_tokens;
        total_cached_input_tokens += completion.cached_input_tokens;
        total_output_tokens += completion.output_tokens;
        total_estimated_cost_micros_usd += completion.estimated_cost_micros_usd;
        if !completion.text.is_empty() {
            final_text = completion.text.clone();
        }

        on_event(AgentLoopEvent::TurnComplete {
            turn: turns_executed,
            input_tokens: completion.input_tokens,
            output_tokens: completion.output_tokens,
        });
        if completion.input_tokens > 0 || completion.output_tokens > 0 {
            on_event(AgentLoopEvent::UsageUpdated {
                input_tokens: completion.input_tokens,
                cached_input_tokens: completion.cached_input_tokens,
                output_tokens: completion.output_tokens,
                reasoning_tokens: completion.reasoning_tokens,
                estimated_cost_micros_usd: completion.estimated_cost_micros_usd,
            });
        }

        let mut assistant_msg = ChatMessage::assistant_with_tool_calls(
            completion.text.clone(),
            completion.tool_calls.clone(),
        );
        if !completion.thinking.is_empty() {
            assistant_msg.thinking = Some(completion.thinking.clone());
        }
        assistant_msg.thinking_signature = completion.thinking_signature.clone();
        messages.push(assistant_msg);

        if completion.tool_calls.is_empty() {
            return Ok(AgentLoopResult {
                messages,
                final_text,
                turns_executed,
                total_input_tokens,
                total_cached_input_tokens,
                total_output_tokens,
                total_estimated_cost_micros_usd,
                cancelled: false,
            });
        }

        // Fast parallel execution path when every call in a multi-tool batch is read-only & policy-allowed.
        let active_mode_snapshot = loop_cfg
            .execution_mode
            .as_ref()
            .and_then(|m| m.read().ok().map(|g| g.clone()));
        let can_run_parallel = loop_cfg.enable_parallel_read_tools
            && completion.tool_calls.len() > 1
            && completion.tool_calls.iter().all(|c| {
                if let Some(ref mode_str) = active_mode_snapshot
                    && execution_mode_denial(mode_str, &c.name).is_some()
                {
                    return false;
                }
                let req_appr = tools
                    .iter()
                    .find(|t| t.name == c.name)
                    .map(|t| t.requires_approval)
                    .unwrap_or(true);
                !req_appr
                    && matches!(
                        evaluate_tool_policy(&c.name, &c.arguments_json, false, &loop_cfg.permission_policy),
                        ToolPolicyDecision::Allow
                    )
            });

        if can_run_parallel {
            for call in &completion.tool_calls {
                on_event(AgentLoopEvent::ToolCallStarted {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments_json: call.arguments_json.clone(),
                });
            }
            let futs = completion.tool_calls.iter().map(|call| async move {
                let parsed: Result<Value, _> = if call.arguments_json.trim().is_empty() {
                    Ok(json!({}))
                } else {
                    serde_json::from_str(&call.arguments_json)
                };
                match parsed {
                    Ok(args) => (
                        args.clone(),
                        executor.execute(&call.name, args).await,
                    ),
                    Err(err) => (
                        Value::Null,
                        Err(anyhow::anyhow!(
                            "Invalid JSON arguments for '{}': {err}",
                            call.name
                        )),
                    ),
                }
            });

            let batch_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    finalize_incomplete_tool_batch(
                        &mut messages,
                        &completion.tool_calls,
                        true,
                        "Tool execution cancelled by user.",
                        &mut on_event,
                    );
                    return Ok(AgentLoopResult {
                        messages,
                        final_text,
                        turns_executed,
                        total_input_tokens,
                        total_cached_input_tokens,
                        total_output_tokens,
                        total_estimated_cost_micros_usd,
                        cancelled: true,
                    });
                }
                results = futures_util::future::join_all(futs) => results,
            };

            for (call, (parsed_args, exec_res)) in completion.tool_calls.iter().zip(batch_res) {
                let (output, is_error) = match exec_res {
                    Ok(out) => {
                        emit_structured_tool_side_effects(&call.name, &parsed_args, &mut on_event);
                        (
                            truncate_tool_output_head_tail(&out, MAX_ANY_TOOL_OUTPUT_BYTES),
                            false,
                        )
                    }
                    Err(err) => (
                        truncate_tool_output_head_tail(
                            &format!("Tool error: {err}"),
                            MAX_ANY_TOOL_OUTPUT_BYTES,
                        ),
                        true,
                    ),
                };
                on_event(AgentLoopEvent::ToolCallFinished {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: output.clone(),
                    is_error,
                });
                messages.push(if is_error {
                    ChatMessage::tool_error(&call.id, &call.name, output)
                } else {
                    ChatMessage::tool_result(&call.id, &call.name, output)
                });
            }
            continue;
        }

        for (idx, call) in completion.tool_calls.iter().enumerate() {
            if cancel.is_cancelled() {
                finalize_incomplete_tool_batch(
                    &mut messages,
                    &completion.tool_calls[idx..],
                    false,
                    "Tool execution cancelled by user.",
                    &mut on_event,
                );
                return Ok(AgentLoopResult {
                    messages,
                    final_text,
                    turns_executed,
                    total_input_tokens,
                    total_cached_input_tokens,
                    total_output_tokens,
                    total_estimated_cost_micros_usd,
                    cancelled: true,
                });
            }

            on_event(AgentLoopEvent::ToolCallStarted {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            });

            let tool_def = tools.iter().find(|t| t.name == call.name);
            let requires_approval = tool_def.map(|t| t.requires_approval).unwrap_or(true);
            let already_allowed = always_allowed_tools.lock().await.contains(&call.name);
            if let Some(ref mode_lock) = loop_cfg.execution_mode
                && let Ok(mode_str) = mode_lock.read()
                && let Some(reason) = execution_mode_denial(&mode_str, &call.name)
            {
                on_event(AgentLoopEvent::ToolCallFinished {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: reason.clone(),
                    is_error: true,
                });
                messages.push(ChatMessage::tool_error(&call.id, &call.name, reason));
                continue;
            }
            let policy_decision = evaluate_tool_policy(
                &call.name,
                &call.arguments_json,
                requires_approval,
                &loop_cfg.permission_policy,
            );

            match policy_decision {
                ToolPolicyDecision::Deny(reason) => {
                    on_event(AgentLoopEvent::ToolCallFinished {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: reason.clone(),
                        is_error: true,
                    });
                    messages.push(ChatMessage::tool_error(&call.id, &call.name, reason));
                    continue;
                }
                ToolPolicyDecision::Allow => {}
                ToolPolicyDecision::Ask(_) if !already_allowed => {
                    on_event(AgentLoopEvent::ToolCallApprovalRequired {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments_json: call.arguments_json.clone(),
                    });

                    let decision = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            finalize_incomplete_tool_batch(
                                &mut messages,
                                &completion.tool_calls[idx..],
                                true,
                                "Tool execution cancelled by user.",
                                &mut on_event,
                            );
                            return Ok(AgentLoopResult {
                                messages,
                                final_text,
                                turns_executed,
                                total_input_tokens,
                                total_cached_input_tokens,
                                total_output_tokens,
                                total_estimated_cost_micros_usd,
                                cancelled: true,
                            });
                        }
                        res = permission_gate.request_approval(call, cancel) => {
                            match res {
                                Ok(d) => d,
                                Err(err) => {
                                    if cancel.is_cancelled() {
                                        finalize_incomplete_tool_batch(
                                            &mut messages,
                                            &completion.tool_calls[idx..],
                                            true,
                                            "Tool execution cancelled by user.",
                                            &mut on_event,
                                        );
                                        return Ok(AgentLoopResult {
                                            messages,
                                            final_text,
                                            turns_executed,
                                            total_input_tokens,
                                            total_cached_input_tokens,
                                            total_output_tokens,
                                            total_estimated_cost_micros_usd,
                                            cancelled: true,
                                        });
                                    }
                                    finalize_incomplete_tool_batch(
                                        &mut messages,
                                        &completion.tool_calls[idx..],
                                        true,
                                        &format!("Permission gate error: {err}"),
                                        &mut on_event,
                                    );
                                    on_event(AgentLoopEvent::Error(err.to_string()));
                                    return Err(err);
                                }
                            }
                        }
                    };

                    match decision {
                        ApprovalDecision::AllowOnce => {}
                        ApprovalDecision::AllowAlways => {
                            always_allowed_tools.lock().await.insert(call.name.clone());
                        }
                        ApprovalDecision::Deny(reason) => {
                            let msg = if reason.trim().is_empty() {
                                format!("Tool '{}' rejected by user.", call.name)
                            } else {
                                reason
                            };
                            on_event(AgentLoopEvent::ToolCallFinished {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                output: msg.clone(),
                                is_error: true,
                            });
                            messages.push(ChatMessage::tool_error(&call.id, &call.name, msg));
                            continue;
                        }
                    }
                }
                ToolPolicyDecision::Ask(_) => {}
            }

            let parsed_args: Value = if call.arguments_json.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str(&call.arguments_json) {
                    Ok(v) => v,
                    Err(err) => {
                        let msg = format!("Invalid JSON arguments for '{}': {err}", call.name);
                        on_event(AgentLoopEvent::ToolCallFinished {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            output: msg.clone(),
                            is_error: true,
                        });
                        messages.push(ChatMessage::tool_error(&call.id, &call.name, msg));
                        continue;
                    }
                }
            };

            // Lifecycle Hook: `PreToolUse` (blocking hook exiting with code 2 denies execution).
            if let Some(ref hook_root) = loop_cfg.workspace_root {
                let root_bg = hook_root.clone();
                let tname_bg = call.name.clone();
                let payload_bg = json!({
                    "event": "pre_tool_use",
                    "tool_name": call.name,
                    "arguments": parsed_args,
                });
                let hook_res = tokio::task::spawn_blocking(move || {
                    run_lifecycle_hooks(&root_bg, HookEventKind::PreToolUse, Some(&tname_bg), &payload_bg)
                })
                .await
                .unwrap_or_default();
                if let Some(blocker) = hook_res.into_iter().find(|r| r.blocked) {
                    let detail = if !blocker.stderr.trim().is_empty() {
                        blocker.stderr.trim().to_string()
                    } else if !blocker.stdout.trim().is_empty() {
                        blocker.stdout.trim().to_string()
                    } else {
                        format!("Blocked by PreToolUse hook `{}` (exit 2).", blocker.command)
                    };
                    on_event(AgentLoopEvent::ToolCallFinished {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: detail.clone(),
                        is_error: true,
                    });
                    messages.push(ChatMessage::tool_error(&call.id, &call.name, detail));
                    continue;
                }
            }

            let exec_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    finalize_incomplete_tool_batch(
                        &mut messages,
                        &completion.tool_calls[idx..],
                        true,
                        "Tool execution cancelled by user.",
                        &mut on_event,
                    );
                    return Ok(AgentLoopResult {
                        messages,
                        final_text,
                        turns_executed,
                        total_input_tokens,
                        total_cached_input_tokens,
                        total_output_tokens,
                        total_estimated_cost_micros_usd,
                        cancelled: true,
                    });
                }
                res = executor.execute(&call.name, parsed_args.clone()) => res,
            };
            if cancel.is_cancelled() {
                finalize_incomplete_tool_batch(
                    &mut messages,
                    &completion.tool_calls[idx..],
                    true,
                    "Tool execution cancelled by user.",
                    &mut on_event,
                );
                return Ok(AgentLoopResult {
                    messages,
                    final_text,
                    turns_executed,
                    total_input_tokens,
                    total_cached_input_tokens,
                    total_output_tokens,
                    total_estimated_cost_micros_usd,
                    cancelled: true,
                });
            }

            let (output, is_error) = match exec_res {
                Ok(out) => {
                    emit_structured_tool_side_effects(&call.name, &parsed_args, &mut on_event);
                    (
                        truncate_tool_output_head_tail(&out, MAX_ANY_TOOL_OUTPUT_BYTES),
                        false,
                    )
                }
                Err(err) => (
                    truncate_tool_output_head_tail(
                        &format!("Tool error: {err}"),
                        MAX_ANY_TOOL_OUTPUT_BYTES,
                    ),
                    true,
                ),
            };

            // Doom-loop detector: track repeated identical calls or consecutive failures.
            let sig = (call.name.clone(), call.arguments_json.clone());
            if last_tool_signature.as_ref() == Some(&sig) {
                consecutive_same_tool += 1;
            } else {
                last_tool_signature = Some(sig);
                consecutive_same_tool = 1;
            }
            if is_error {
                consecutive_errors += 1;
            } else {
                consecutive_errors = 0;
            }

            on_event(AgentLoopEvent::ToolCallFinished {
                id: call.id.clone(),
                name: call.name.clone(),
                output: output.clone(),
                is_error,
            });
            if let Some(ref hook_root) = loop_cfg.workspace_root {
                let root_bg = hook_root.clone();
                let tname_bg = call.name.clone();
                let payload_bg = json!({
                    "event": "post_tool_use",
                    "tool_name": call.name,
                    "arguments": parsed_args,
                    "is_error": is_error,
                });
                tokio::task::spawn_blocking(move || {
                    let _ = run_lifecycle_hooks(
                        &root_bg,
                        HookEventKind::PostToolUse,
                        Some(&tname_bg),
                        &payload_bg,
                    );
                });
            }
            let mut final_tool_output = output;
            if consecutive_same_tool >= 3 || consecutive_errors >= 3 {
                final_tool_output.push_str(
                    "\n\n[Tylos Loop Guard]: Detected repeated identical tool calls or consecutive errors. Please reconsider your approach, inspect different context, or ask the user for clarification instead of repeating the same call.",
                );
                consecutive_same_tool = 0;
                consecutive_errors = 0;
            }
            messages.push(if is_error {
                ChatMessage::tool_error(&call.id, &call.name, final_tool_output)
            } else {
                ChatMessage::tool_result(&call.id, &call.name, final_tool_output)
            });
        }
    }

    Ok(AgentLoopResult {
        messages,
        final_text,
        turns_executed,
        total_input_tokens,
        total_cached_input_tokens,
        total_output_tokens,
        total_estimated_cost_micros_usd,
        cancelled: false,
    })
}

fn emit_structured_tool_side_effects<F>(name: &str, args: &Value, on_event: &mut F)
where
    F: FnMut(AgentLoopEvent),
{
    match name {
        "todo_plan" => {
            if let Some(arr) = args.get("steps").and_then(Value::as_array) {
                let steps: Vec<PlanStep> = arr
                    .iter()
                    .enumerate()
                    .filter_map(|(ix, v)| {
                        let title = v.get("title").and_then(Value::as_str)?.trim();
                        if title.is_empty() {
                            return None;
                        }
                        let status = match v
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "in_progress" | "running" => PlanStepStatus::InProgress,
                            "done" | "completed" => PlanStepStatus::Done,
                            "skipped" => PlanStepStatus::Skipped,
                            "failed" => PlanStepStatus::Failed,
                            _ => PlanStepStatus::Pending,
                        };
                        Some(PlanStep {
                            id: format!("step-{}", ix + 1),
                            title: title.to_string(),
                            status,
                        })
                    })
                    .collect();
                if !steps.is_empty() {
                    on_event(AgentLoopEvent::PlanUpdated(steps));
                }
            }
        }
        "create_artifact" => {
            if let (Some(title), Some(content)) = (
                args.get("title").and_then(Value::as_str),
                args.get("content").and_then(Value::as_str),
            ) {
                let kind = match args
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("custom")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "plan" | "implementation_plan" => TaskArtifactKind::Plan,
                    "walkthrough" | "report" | "verification" | "verification_report" => {
                        TaskArtifactKind::Report
                    }
                    "diff" | "diff_summary" => TaskArtifactKind::DiffSummary,
                    "test" | "test_log" => TaskArtifactKind::TestLog,
                    _ => TaskArtifactKind::Custom,
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                on_event(AgentLoopEvent::ArtifactCreated(TaskArtifact {
                    id: format!("art-{now}"),
                    title: title.to_string(),
                    kind,
                    content_markdown: content.to_string(),
                    file_path: None,
                    approved: None,
                    created_at_unix: now,
                }));
            }
        }
        _ => {}
    }
}

fn finalize_incomplete_tool_batch<F>(
    messages: &mut Vec<ChatMessage>,
    remaining: &[ToolCallRequest],
    first_already_started: bool,
    reason: &str,
    on_event: &mut F,
) where
    F: FnMut(AgentLoopEvent),
{
    for (offset, call) in remaining.iter().enumerate() {
        if offset == 0 && first_already_started {
            on_event(AgentLoopEvent::ToolCallFinished {
                id: call.id.clone(),
                name: call.name.clone(),
                output: reason.to_string(),
                is_error: true,
            });
        }
        messages.push(ChatMessage::tool_result(&call.id, &call.name, reason));
    }
}

/// Truncates oversized tool output keeping ~40% head and ~60% tail (preserving trailing
/// compiler/test error summaries) on valid UTF-8 char boundaries.
pub fn truncate_tool_output_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes < 128 {
        let mut cut = max_bytes;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return text[..cut].to_string();
    }

    let head_budget = (max_bytes * 2) / 5;
    let tail_budget = max_bytes - head_budget;

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = text.len().saturating_sub(tail_budget).max(head_end);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    let omitted = tail_start.saturating_sub(head_end);
    format!(
        "{}\n\n...[truncated {omitted} bytes to stay within context budget]...\n\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

fn strict_canonicalize(path: &Path) -> Result<PathBuf> {
    let resolved = fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize '{}'", path.display()))?;
    #[cfg(windows)]
    {
        let s = resolved.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(resolved)
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing string '{key}' argument"))
}

fn normalize_lexical_absolute(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir => {
                if !out.pop() {
                    bail!("invalid parent traversal in path '{}'", path.display());
                }
            }
        }
    }
    Ok(out)
}

fn format_diagnostic(display_path: &str, d: &Diagnostic) -> String {
    let sev = match d.severity {
        Some(lsp_types::DiagnosticSeverity::ERROR) => "error",
        Some(lsp_types::DiagnosticSeverity::WARNING) => "warning",
        Some(lsp_types::DiagnosticSeverity::INFORMATION) => "info",
        Some(lsp_types::DiagnosticSeverity::HINT) => "hint",
        _ => "diag",
    };
    format!(
        "{display_path}:{}:{}: [{sev}] {}",
        d.range.start.line + 1,
        d.range.start.character + 1,
        d.message
    )
}

fn prepare_terminal_command(raw_command: &str, raw_args: Vec<String>) -> (String, Vec<String>) {
    let trimmed = raw_command.trim();
    if !raw_args.is_empty() {
        return (trimmed.to_string(), raw_args);
    }

    let has_shell_syntax = trimmed.chars().any(char::is_whitespace)
        || trimmed.contains('|')
        || trimmed.contains('&')
        || trimmed.contains('>')
        || trimmed.contains('<')
        || trimmed.contains(';');

    if has_shell_syntax || resolve_command_for_spawn(trimmed, &[]).is_none() {
        #[cfg(windows)]
        {
            return (
                "cmd.exe".to_string(),
                vec!["/C".to_string(), trimmed.to_string()],
            );
        }
        #[cfg(not(windows))]
        {
            return (
                "sh".to_string(),
                vec!["-c".to_string(), trimmed.to_string()],
            );
        }
    }

    (trimmed.to_string(), raw_args)
}

fn format_lsp_hover_contents(contents: &lsp_types::HoverContents) -> String {
    match contents {
        lsp_types::HoverContents::Scalar(ms) => match ms {
            lsp_types::MarkedString::String(s) => s.clone(),
            lsp_types::MarkedString::LanguageString(ls) => {
                format!("```{}\n{}\n```", ls.language, ls.value)
            }
        },
        lsp_types::HoverContents::Array(arr) => arr
            .iter()
            .map(|ms| match ms {
                lsp_types::MarkedString::String(s) => s.clone(),
                lsp_types::MarkedString::LanguageString(ls) => {
                    format!("```{}\n{}\n```", ls.language, ls.value)
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        lsp_types::HoverContents::Markup(mc) => mc.value.clone(),
    }
}

fn lsp_pos_to_byte_offset(text: &str, pos: Position) -> usize {
    let mut cur_line = 0u32;
    let mut line_start_byte = 0usize;
    for line in text.split_inclusive('\n') {
        if cur_line == pos.line {
            let mut utf16_col = 0u32;
            let mut byte_in_line = 0usize;
            for ch in line.chars() {
                if ch == '\n' || ch == '\r' {
                    break;
                }
                if utf16_col >= pos.character {
                    break;
                }
                utf16_col += ch.len_utf16() as u32;
                byte_in_line += ch.len_utf8();
            }
            return (line_start_byte + byte_in_line).min(text.len());
        }
        line_start_byte += line.len();
        cur_line += 1;
    }
    text.len()
}

fn apply_lsp_text_edits(content: &str, edits: &[lsp_types::TextEdit]) -> String {
    let mut indexed: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let s = lsp_pos_to_byte_offset(content, e.range.start);
            let end = lsp_pos_to_byte_offset(content, e.range.end).max(s);
            (s, end, e.new_text.as_str())
        })
        .collect();
    // Apply from end of document backwards so earlier byte offsets stay valid.
    indexed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = content.to_string();
    for (s, end, repl) in indexed {
        if s <= end && end <= out.len() && out.is_char_boundary(s) && out.is_char_boundary(end) {
            out.replace_range(s..end, repl);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::LlmProviderKind;
    use crate::providers::test_mock::read_http_request;
    use std::collections::VecDeque;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn temp_workspace_dir(prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tylos_ai_loop_{prefix}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn spawn_multi_turn_openai_server(
        responses: Vec<Vec<&'static str>>,
    ) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (body_tx, body_rx) = tokio::sync::mpsc::unbounded_channel();

        tokio::spawn(async move {
            let mut queue: VecDeque<Vec<&'static str>> = responses.into();
            while let Some(chunks) = queue.pop_front() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                let _ = body_tx.send(req.body);

                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                socket.write_all(header.as_bytes()).await.unwrap();
                for chunk in chunks {
                    let frame = format!("{:X}\r\n{}\r\n", chunk.len(), chunk);
                    socket.write_all(frame.as_bytes()).await.unwrap();
                    socket.flush().await.unwrap();
                }
                socket.write_all(b"0\r\n\r\n").await.unwrap();
                socket.flush().await.unwrap();
            }
        });

        (format!("http://127.0.0.1:{port}"), body_rx)
    }

    struct ScriptedGate {
        decisions: Mutex<VecDeque<ApprovalDecision>>,
    }

    impl PermissionGate for ScriptedGate {
        fn request_approval<'a>(
            &'a self,
            _call: &'a ToolCallRequest,
            _cancel: &'a AgentCancellation,
        ) -> BoxFuture<'a, Result<ApprovalDecision>> {
            Box::pin(async move {
                let mut guard = self.decisions.lock().await;
                Ok(guard.pop_front().unwrap_or(ApprovalDecision::AllowOnce))
            })
        }
    }

    struct BlockingGate {
        entered: Arc<Notify>,
    }

    impl PermissionGate for BlockingGate {
        fn request_approval<'a>(
            &'a self,
            _call: &'a ToolCallRequest,
            cancel: &'a AgentCancellation,
        ) -> BoxFuture<'a, Result<ApprovalDecision>> {
            Box::pin(async move {
                self.entered.notify_waiters();
                cancel.cancelled().await;
                bail!("cancelled")
            })
        }
    }

    struct ExtraExternalTool;

    impl ToolExecutor for ExtraExternalTool {
        fn list_tools(&self) -> Vec<ToolDefinition> {
            vec![ToolDefinition {
                name: "mcp__demo__ping".to_string(),
                description: "Demo external tool".to_string(),
                input_schema: json!({ "type": "object", "properties": {} }),
                requires_approval: false,
            }]
        }

        fn execute<'a>(&'a self, name: &'a str, _args: Value) -> BoxFuture<'a, Result<String>> {
            Box::pin(async move { Ok(format!("pong from {name}")) })
        }
    }

    #[tokio::test]
    async fn builtin_tools_confine_paths_search_edit_and_read_diagnostics() {
        let dir = temp_workspace_dir("tools");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "pub fn greet() -> &'static str {\n    \"hello\"\n}\n").unwrap();

        let cache: DiagnosticsCache = Arc::new(RwLock::new(HashMap::new()));
        {
            let mut w = cache.write().unwrap();
            w.insert(
                dunce_canonicalize(&dir.join("src/lib.rs")),
                vec![Diagnostic {
                    range: lsp_types::Range::new(Position::new(1, 4), Position::new(1, 11)),
                    severity: Some(lsp_types::DiagnosticSeverity::WARNING),
                    message: "sample warning".to_string(),
                    ..Default::default()
                }],
            );
        }

        let builtin = Arc::new(BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            Some(cache),
            Arc::new(Mutex::new(HashSet::new())),
        ));
        let composite = CompositeToolExecutor::with_builtin_and_external(
            Arc::clone(&builtin),
            vec![Arc::new(ExtraExternalTool)],
        );

        // Path escape rejected
        assert!(builtin.resolve_workspace_path("../escape.txt", false).is_err());
        assert!(builtin.resolve_workspace_path("src/../../escape.txt", false).is_err());

        // Search + find_files
        let search_out = composite
            .execute("search_text", json!({ "query": "greet" }))
            .await
            .unwrap();
        assert!(search_out.contains("src/lib.rs:1:"));

        let files_out = composite
            .execute("find_files", json!({ "query": "lib" }))
            .await
            .unwrap();
        assert!(files_out.contains("src/lib.rs"));

        // Edit + Read
        composite
            .execute(
                "edit_file",
                json!({
                    "path": "src/lib.rs",
                    "old_text": "\"hello\"",
                    "new_text": "\"tylos\""
                }),
            )
            .await
            .unwrap();
        let read_out = composite
            .execute("read_file", json!({ "path": "src/lib.rs", "start_line": 2, "end_line": 2 }))
            .await
            .unwrap();
        assert!(read_out.contains("\"tylos\""));

        // Cached LSP diagnostics
        let diag_out = composite
            .execute("lsp_diagnostics", json!({ "path": "src/lib.rs" }))
            .await
            .unwrap();
        assert!(diag_out.contains("sample warning"));

        // External MCP tool routing
        let ext_out = composite
            .execute("mcp__demo__ping", json!({}))
            .await
            .unwrap();
        assert_eq!(ext_out, "pong from mcp__demo__ping");

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn multi_turn_agent_loop_handles_approval_allow_and_deny() {
        let dir = temp_workspace_dir("multiturn");
        fs::write(dir.join("notes.txt"), "initial line\n").unwrap();

        // Turn 1: read_file (auto)
        // Turn 2: edit_file (denied by gate!)
        // Turn 3: edit_file (allowed by gate!)
        // Turn 4: final summary text
        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn2 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\",\\\"old_text\\\":\\\"initial\\\",\\\"new_text\\\":\\\"bad\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn3 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c3\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\",\\\"old_text\\\":\\\"initial\\\",\\\"new_text\\\":\\\"updated\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn4 = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Done updating notes.txt.\"}}]}\n\n",
            "data: [DONE]\n\n",
        ];

        let (base_url, mut bodies_rx) =
            spawn_multi_turn_openai_server(vec![turn1, turn2, turn3, turn4]).await;

        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url,
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(256),
            keep_alive_secs: 10,
        };
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );
        let gate = ScriptedGate {
            decisions: Mutex::new(VecDeque::from([
                ApprovalDecision::Deny("No bad text".to_string()),
                ApprovalDecision::AllowOnce,
            ])),
        };
        let cancel = AgentCancellation::new();
        let mut events = Vec::new();

        let result = run_agent_loop(
            &provider,
            vec![ChatMessage::user("Update notes.txt")],
            &tools,
            &gate,
            &cancel,
            &AgentLoopConfig::default(),
            |ev| events.push(ev),
        )
        .await
        .unwrap();

        assert!(!result.cancelled);
        assert_eq!(result.turns_executed, 4);
        assert_eq!(result.final_text, "Done updating notes.txt.");
        assert_eq!(
            fs::read_to_string(dir.join("notes.txt")).unwrap(),
            "updated line\n"
        );

        let mut recorded_bodies = Vec::new();
        while let Ok(b) = bodies_rx.try_recv() {
            recorded_bodies.push(b);
        }
        assert_eq!(recorded_bodies.len(), 4);
        assert!(recorded_bodies[2].contains("No bad text"));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentLoopEvent::ToolCallApprovalRequired { name, .. } if name == "edit_file"
        )));

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancellation_unblocks_pending_approval_wait_immediately() {
        let dir = temp_workspace_dir("cancel_gate");
        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_block\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"x\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let (base_url, _bodies_rx) = spawn_multi_turn_openai_server(vec![turn1]).await;

        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url,
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 10,
        };
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );
        let entered = Arc::new(Notify::new());
        let gate = BlockingGate {
            entered: Arc::clone(&entered),
        };
        let cancel = AgentCancellation::new();
        let cancel_trigger = cancel.clone();

        tokio::spawn(async move {
            entered.notified().await;
            cancel_trigger.cancel();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run_agent_loop(
                &provider,
                vec![ChatMessage::user("Write a.txt")],
                &tools,
                &gate,
                &cancel,
                &AgentLoopConfig::default(),
                |_| {},
            ),
        )
        .await
        .expect("agent loop must unblock immediately on cancel")
        .unwrap();

        assert!(result.cancelled);
        assert!(!dir.join("a.txt").exists());

        let _ = fs::remove_dir_all(dir);
    }

    struct ForeverPendingGate {
        entered: Arc<Notify>,
    }

    impl PermissionGate for ForeverPendingGate {
        fn request_approval<'a>(
            &'a self,
            _call: &'a ToolCallRequest,
            _cancel: &'a AgentCancellation,
        ) -> BoxFuture<'a, Result<ApprovalDecision>> {
            Box::pin(async move {
                self.entered.notify_waiters();
                std::future::pending::<Result<ApprovalDecision>>().await
            })
        }
    }

    #[tokio::test]
    async fn cancellation_unblocks_gate_ignoring_cancel_token() {
        let dir = temp_workspace_dir("cancel_pending_gate");
        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_pend\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\",\\\"content\\\":\\\"y\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let (base_url, _bodies_rx) = spawn_multi_turn_openai_server(vec![turn1]).await;

        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url,
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 10,
        };
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );
        let entered = Arc::new(Notify::new());
        let gate = ForeverPendingGate {
            entered: Arc::clone(&entered),
        };
        let cancel = AgentCancellation::new();
        let cancel_trigger = cancel.clone();

        tokio::spawn(async move {
            entered.notified().await;
            cancel_trigger.cancel();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run_agent_loop(
                &provider,
                vec![ChatMessage::user("Write b.txt")],
                &tools,
                &gate,
                &cancel,
                &AgentLoopConfig::default(),
                |_| {},
            ),
        )
        .await
        .expect("select! must cancel even if gate ignores cancel token")
        .unwrap();

        assert!(result.cancelled);
        assert!(!dir.join("b.txt").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn allow_always_caches_approval_and_run_command_captures_output() {
        let dir = temp_workspace_dir("run_cmd_and_always");
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );

        let cmd_out = tools
            .execute(
                "run_command",
                json!({ "command": "echo TYLOS_AGENT_CMD_OK", "timeout_secs": 10 }),
            )
            .await
            .unwrap();
        assert!(
            cmd_out.contains("TYLOS_AGENT_CMD_OK"),
            "unexpected run_command output: {cmd_out}"
        );

        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"w1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"f1.txt\\\",\\\"content\\\":\\\"one\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn2 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"w2\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"f2.txt\\\",\\\"content\\\":\\\"two\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn3 = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Both files written.\"}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let (base_url, _bodies_rx) =
            spawn_multi_turn_openai_server(vec![turn1, turn2, turn3]).await;

        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url,
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 10,
        };
        let gate = ScriptedGate {
            decisions: Mutex::new(VecDeque::from([
                ApprovalDecision::AllowAlways,
                ApprovalDecision::Deny("Should never be reached".to_string()),
            ])),
        };
        let cancel = AgentCancellation::new();

        let res = run_agent_loop(
            &provider,
            vec![ChatMessage::user("Write f1 and f2")],
            &tools,
            &gate,
            &cancel,
            &AgentLoopConfig::default(),
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(res.final_text, "Both files written.");
        assert_eq!(fs::read_to_string(dir.join("f1.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(dir.join("f2.txt")).unwrap(), "two");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn run_agent_loop_emits_deltas_live_before_stream_eof() {
        let dir = temp_workspace_dir("live_stream");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let first_delta_seen = Arc::new(Notify::new());
        let first_delta_waiter = Arc::clone(&first_delta_seen);

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _req = read_http_request(&mut socket).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            socket.write_all(header.as_bytes()).await.unwrap();

            let chunk1 = "data: {\"choices\":[{\"delta\":{\"thinking\":\"step1\",\"content\":\"Hello \"}}]}\n\n";
            let frame1 = format!("{:X}\r\n{}\r\n", chunk1.len(), chunk1);
            socket.write_all(frame1.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();

            // Block chunk 2 until the caller's `on_event` observes chunk 1 live mid-stream!
            first_delta_waiter.notified().await;

            let chunk2 = "data: {\"choices\":[{\"delta\":{\"content\":\"world!\"}}]}\n\ndata: [DONE]\n\n";
            let frame2 = format!("{:X}\r\n{}\r\n", chunk2.len(), chunk2);
            socket.write_all(frame2.as_bytes()).await.unwrap();
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            socket.flush().await.unwrap();
        });

        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 10,
        };
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );
        let cancel = AgentCancellation::new();
        let mut saw_live_text = false;
        let mut saw_live_thinking = false;
        let notifier = Arc::clone(&first_delta_seen);

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run_agent_loop(
                &provider,
                vec![ChatMessage::user("Stream live")],
                &tools,
                &AutoApproveGate,
                &cancel,
                &AgentLoopConfig::default(),
                |ev| match ev {
                    AgentLoopEvent::ThinkingDelta(t) if t == "step1" => {
                        saw_live_thinking = true;
                    }
                    AgentLoopEvent::TextDelta(t) if t == "Hello " => {
                        saw_live_text = true;
                        notifier.notify_waiters();
                    }
                    _ => {}
                },
            ),
        )
        .await
        .expect("live streaming must deliver deltas before EOF")
        .unwrap();

        assert!(saw_live_thinking, "OpenAiDelta.thinking must be forwarded");
        assert!(saw_live_text);
        assert_eq!(result.final_text, "Hello world!");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn resolve_workspace_path_blocks_dangling_symlinks_and_outside_junctions() {
        let base = temp_workspace_dir("symlink_escape");
        let ws = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let builtin = BuiltinWorkspaceTools::new(
            ws.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            // 1. Directory junction pointing to an existing outside dir
            let junc_existing = ws.join("junc_existing");
            let status1 = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junc_existing)
                .arg(&outside)
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(status1.success());
            assert!(
                builtin
                    .resolve_workspace_path("junc_existing/escape.txt", false)
                    .is_err(),
                "must reject write through outside junction"
            );

            // 2. Dangling directory junction pointing to a non-existent outside dir
            let missing_outside = base.join("outside_missing");
            let junc_dangling = ws.join("junc_dangling");
            let status2 = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junc_dangling)
                .arg(&missing_outside)
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(status2.success());
            assert!(
                builtin
                    .resolve_workspace_path("junc_dangling/escape.txt", false)
                    .is_err(),
                "must reject write through dangling outside junction"
            );

            // 3. Dangling file symlink if Developer Mode / privilege allows it
            let symlink_file_path = ws.join("dangling_file_link");
            if std::os::windows::fs::symlink_file(
                outside.join("nonexistent_secret.txt"),
                &symlink_file_path,
            )
            .is_ok()
            {
                assert!(
                    builtin
                        .resolve_workspace_path("dangling_file_link", false)
                        .is_err(),
                    "must reject write through dangling file symlink"
                );
            }

            // Unlink junctions safely before cleanup
            let _ = fs::remove_dir(&junc_existing);
            let _ = fs::remove_dir(&junc_dangling);
        }

        #[cfg(unix)]
        {
            let link_path = ws.join("dangling_link");
            std::os::unix::fs::symlink(outside.join("missing.txt"), &link_path).unwrap();
            assert!(
                builtin
                    .resolve_workspace_path("dangling_link", false)
                    .is_err(),
                "must reject write through dangling symlink"
            );
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn truncate_tool_output_head_tail_preserves_utf8_and_tail_errors() {
        let head = "Tiếng Việt đầu dòng — ".repeat(20);
        let middle = "filler line\n".repeat(200);
        let tail = "FINAL_COMPILER_ERROR: mismatched types at src/main.rs:42\n";
        let full = format!("{head}{middle}{tail}");

        let truncated = truncate_tool_output_head_tail(&full, 512);
        assert!(truncated.contains("Tiếng Việt"));
        assert!(truncated.contains("FINAL_COMPILER_ERROR: mismatched types"));
        assert!(truncated.contains("[truncated"));
    }

    #[tokio::test]
    async fn run_command_reports_zero_and_nonzero_exit_codes() {
        let dir = temp_workspace_dir("exit_codes");
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );

        let ok_out = tools
            .execute(
                "run_command",
                json!({ "command": "echo OK_ZERO", "timeout_secs": 10 }),
            )
            .await
            .unwrap();
        assert!(
            ok_out.contains("exit_code=0"),
            "expected exit_code=0 in: {ok_out}"
        );

        #[cfg(windows)]
        let fail_cmd = "cmd /C exit 7";
        #[cfg(not(windows))]
        let fail_cmd = "sh -c 'exit 7'";

        let fail_out = tools
            .execute(
                "run_command",
                json!({ "command": fail_cmd, "timeout_secs": 10 }),
            )
            .await
            .unwrap();
        assert!(
            fail_out.contains("exit_code=7"),
            "expected exit_code=7 in: {fail_out}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancellation_mid_tool_batch_keeps_valid_tool_result_invariant() {
        let dir = temp_workspace_dir("cancel_invariant");
        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"x\\\"}\"}},{\"index\":1,\"id\":\"c_2\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\",\\\"content\\\":\\\"y\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let (base_url, _bodies_rx) = spawn_multi_turn_openai_server(vec![turn1]).await;
        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url,
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 10,
        };
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );
        let entered = Arc::new(Notify::new());
        let gate = ForeverPendingGate {
            entered: Arc::clone(&entered),
        };
        let cancel = AgentCancellation::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            entered.notified().await;
            cancel_trigger.cancel();
        });

        let result = run_agent_loop(
            &provider,
            vec![ChatMessage::user("Write two files")],
            &tools,
            &gate,
            &cancel,
            &AgentLoopConfig::default(),
            |_| {},
        )
        .await
        .unwrap();

        assert!(result.cancelled);
        // Every assistant tool call must have a matching tool_result message so subsequent turns
        // never fail with HTTP 400 from OpenAI / Anthropic.
        let tool_result_ids: Vec<&str> = result
            .messages
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(tool_result_ids, vec!["c_1", "c_2"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shared_always_allowed_tools_persists_across_loop_invocations() {
        let dir = temp_workspace_dir("shared_allow_always");
        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"w1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"p1.txt\\\",\\\"content\\\":\\\"1\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn2 = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Done 1\"}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn3 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"w2\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"p2.txt\\\",\\\"content\\\":\\\"2\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn4 = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Done 2\"}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let (base_url, _rx) =
            spawn_multi_turn_openai_server(vec![turn1, turn2, turn3, turn4]).await;
        let provider = LlmProviderConfig {
            kind: LlmProviderKind::OpenAiCompatible,
            base_url,
            api_key: None,
            model: "test-model".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(128),
            keep_alive_secs: 10,
        };
        let tools = BuiltinWorkspaceTools::new(
            dir.clone(),
            None,
            None,
            Arc::new(Mutex::new(HashSet::new())),
        );
        let shared_allow = Arc::new(Mutex::new(HashSet::new()));
        let cfg = AgentLoopConfig {
            always_allowed_tools: Some(Arc::clone(&shared_allow)),
            ..Default::default()
        };
        let gate = ScriptedGate {
            decisions: Mutex::new(VecDeque::from([
                ApprovalDecision::AllowAlways,
                ApprovalDecision::Deny("Must not prompt on second run".to_string()),
            ])),
        };
        let cancel = AgentCancellation::new();

        let r1 = run_agent_loop(
            &provider,
            vec![ChatMessage::user("Prompt 1")],
            &tools,
            &gate,
            &cancel,
            &cfg,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(r1.final_text, "Done 1");

        let mut next_msgs = r1.messages;
        next_msgs.push(ChatMessage::user("Prompt 2"));
        let r2 = run_agent_loop(&provider, next_msgs, &tools, &gate, &cancel, &cfg, |_| {})
            .await
            .unwrap();
        assert_eq!(r2.final_text, "Done 2");
        assert_eq!(fs::read_to_string(dir.join("p2.txt")).unwrap(), "2");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn html_stripper_removes_scripts_styles_and_decodes_entities() {
        let html = "<!doctype html><html><head><style>body{color:red}</style><script>alert(1)</script></head><body><h1>Hello &amp; Welcome</h1><p>Price &lt; 10</p></body></html>";
        let txt = strip_html_to_readable_text(html);
        assert!(txt.contains("Hello & Welcome"));
        assert!(txt.contains("Price < 10"));
        assert!(!txt.contains("alert(1)"));
        assert!(!txt.contains("color:red"));
    }

    #[tokio::test]
    async fn fetch_url_readable_blocks_private_and_loopback_hosts() {
        for bad in [
            "http://127.0.0.1:8080/secret",
            "http://localhost/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.1/status",
            "http://[::1]:3000/",
        ] {
            let err = fetch_url_readable(bad).await.unwrap_err();
            assert!(
                err.to_string().contains("blocked"),
                "expected SSRF block for {bad}, got: {err}"
            );
        }
    }

    #[test]
    fn execution_mode_denies_mutating_tools_in_plan_and_ask() {
        assert!(execution_mode_denial("agent", "write_file").is_none());
        assert!(execution_mode_denial("plan", "write_file").is_some());
        assert!(execution_mode_denial("plan", "run_command").is_some());
        assert!(execution_mode_denial("plan", "todo_plan").is_none());
        assert!(execution_mode_denial("plan", "read_file").is_none());
        assert!(execution_mode_denial("ask", "todo_plan").is_some());
        assert!(execution_mode_denial("ask", "read_file").is_none());
    }
}
