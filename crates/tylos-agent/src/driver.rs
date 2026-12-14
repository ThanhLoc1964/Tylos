//! Core multi-tier agent driver abstractions, unified status lifecycle,
//! profile definitions, and broadcast event types for `tylos-agent`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};
use tylos_ai::{DiagnosticsCache, HardwareProfile, LlmProviderConfig, ManagedSidecar};
use tylos_lsp::LspManager;
use tylos_terminal::TerminalSession;
use tylos_workspace::{
    GitCheckpoint, McpServerConfig, PermissionPolicyConfig, PersistedAttachment, PersistedMessage,
    PersistedMessageRole, PlanStep, TaskArtifact,
};

/// Boxed `Send` future alias used across async driver traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Sentinel value stored in [`AgentProfile::env`] to signal that an inherited host
/// environment variable must be removed (`env_remove`) when spawning a subprocess.
pub const ENV_REMOVE_SENTINEL: &str = "\0__TYLOS_UNSET__";

/// Unified execution status across ACP, Managed PTY, and Native AI sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AgentStatus {
    Working,
    WaitingForInput,
    #[default]
    Idle,
    Exited,
    Failed,
}

impl AgentStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Working | Self::WaitingForInput)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::WaitingForInput => "Waiting for Input",
            Self::Idle => "Idle",
            Self::Exited => "Exited",
            Self::Failed => "Failed",
        }
    }
}

/// Execution tier of an `AgentProfile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentTier {
    /// Tier 1: Agent Client Protocol (JSON-RPC 2.0 over stdio).
    Acp,
    /// Tier 2: Managed CLI running inside a native ConPTY/PTY.
    ManagedPty,
    /// Tier 3: Built-in streaming LLM tool-calling loop with workspace tools + MCP.
    NativeAi,
}

impl AgentTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Acp => "ACP",
            Self::ManagedPty => "PTY",
            Self::NativeAi => "Native",
        }
    }
}

/// User decision responding to an interactive tool/command permission prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionDecision {
    ApproveOnce,
    ApproveAlways,
    Reject,
}

/// Descriptor for a built-in, BYOS, or provider-backed agent profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub name: String,
    pub tier: AgentTier,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub llm_config: Option<LlmProviderConfig>,
    pub is_builtin: bool,
    pub available_hint: Option<String>,
}

/// Lifecycle state of an agent tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ToolCallStatus {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
}

/// Unified streaming and lifecycle events emitted by all agent tiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentEvent {
    StatusChanged {
        task_id: String,
        thread_id: String,
        status: AgentStatus,
        reason: Option<String>,
    },
    ThinkingDelta {
        task_id: String,
        thread_id: String,
        delta: String,
    },
    MarkdownDelta {
        task_id: String,
        thread_id: String,
        delta: String,
    },
    ToolCallUpdate {
        task_id: String,
        thread_id: String,
        tool_call_id: String,
        name: String,
        arguments_json: String,
        status: ToolCallStatus,
        output: Option<String>,
    },
    PermissionRequired {
        task_id: String,
        thread_id: String,
        request_id: String,
        tool_name: String,
        description: String,
        arguments_json: String,
    },
    PtyOutputUpdated {
        task_id: String,
        thread_id: String,
        text_delta: String,
    },
    TurnCompleted {
        task_id: String,
        thread_id: String,
        summary: Option<String>,
    },
    UsageUpdated {
        task_id: String,
        thread_id: String,
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        estimated_cost_micros_usd: u64,
    },
    PlanUpdated {
        task_id: String,
        thread_id: String,
        steps: Vec<PlanStep>,
    },
    ArtifactCreated {
        task_id: String,
        thread_id: String,
        artifact: TaskArtifact,
    },
    CheckpointCreated {
        task_id: String,
        thread_id: String,
        checkpoint: GitCheckpoint,
    },
    Error {
        task_id: String,
        thread_id: String,
        message: String,
    },
}

impl AgentEvent {
    pub fn task_id(&self) -> &str {
        match self {
            Self::StatusChanged { task_id, .. }
            | Self::ThinkingDelta { task_id, .. }
            | Self::MarkdownDelta { task_id, .. }
            | Self::ToolCallUpdate { task_id, .. }
            | Self::PermissionRequired { task_id, .. }
            | Self::PtyOutputUpdated { task_id, .. }
            | Self::TurnCompleted { task_id, .. }
            | Self::UsageUpdated { task_id, .. }
            | Self::PlanUpdated { task_id, .. }
            | Self::ArtifactCreated { task_id, .. }
            | Self::CheckpointCreated { task_id, .. }
            | Self::Error { task_id, .. } => task_id,
        }
    }

    pub fn thread_id(&self) -> &str {
        match self {
            Self::StatusChanged { thread_id, .. }
            | Self::ThinkingDelta { thread_id, .. }
            | Self::MarkdownDelta { thread_id, .. }
            | Self::ToolCallUpdate { thread_id, .. }
            | Self::PermissionRequired { thread_id, .. }
            | Self::PtyOutputUpdated { thread_id, .. }
            | Self::TurnCompleted { thread_id, .. }
            | Self::UsageUpdated { thread_id, .. }
            | Self::PlanUpdated { thread_id, .. }
            | Self::ArtifactCreated { thread_id, .. }
            | Self::CheckpointCreated { thread_id, .. }
            | Self::Error { thread_id, .. } => thread_id,
        }
    }
}

/// Thread-safe event bus broadcasting [`AgentEvent`]s and tracking live task statuses.
#[derive(Clone)]
pub struct AgentEventBus {
    tx: broadcast::Sender<AgentEvent>,
    statuses: Arc<RwLock<HashMap<String, AgentStatus>>>,
}

impl Default for AgentEventBus {
    fn default() -> Self {
        Self::new(512)
    }
}

impl AgentEventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(16));
        Self {
            tx,
            statuses: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.tx.subscribe()
    }

    /// Broadcasts `event` and synchronously updates the in-memory status map if `StatusChanged`.
    pub fn emit(&self, event: AgentEvent) {
        if let AgentEvent::StatusChanged {
            ref task_id,
            status,
            ..
        } = event
        {
            if let Ok(mut map) = self.statuses.try_write() {
                map.insert(task_id.clone(), status);
            } else {
                let statuses = Arc::clone(&self.statuses);
                let id = task_id.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        statuses.write().await.insert(id, status);
                    });
                }
            }
        }
        let _ = self.tx.send(event);
    }

    /// Updates status synchronously/async-friendly and broadcasts `AgentEvent::StatusChanged`.
    pub async fn set_status(
        &self,
        task_id: impl Into<String>,
        thread_id: impl Into<String>,
        status: AgentStatus,
        reason: Option<String>,
    ) {
        let task_id = task_id.into();
        let thread_id = thread_id.into();
        self.statuses.write().await.insert(task_id.clone(), status);
        let _ = self.tx.send(AgentEvent::StatusChanged {
            task_id,
            thread_id,
            status,
            reason,
        });
    }

    pub async fn status_for(&self, task_id: &str) -> Option<AgentStatus> {
        self.statuses.read().await.get(task_id).copied()
    }

    pub async fn all_statuses(&self) -> HashMap<String, AgentStatus> {
        self.statuses.read().await.clone()
    }

    pub async fn remove_task(&self, task_id: &str) {
        self.statuses.write().await.remove(task_id);
    }
}

/// Shared launch context passed to [`AgentDriver::start_session`].
#[derive(Clone)]
pub struct AgentSessionContext {
    pub task_id: String,
    pub thread_id: String,
    pub workspace_root: PathBuf,
    /// All root directories belonging to the active workspace (for multi-root `.code-workspace` context).
    pub workspace_roots: Vec<PathBuf>,
    /// Friendly name of the active workspace (e.g. `portal-workspace`).
    pub workspace_name: Option<String>,
    pub profile: AgentProfile,
    pub event_bus: AgentEventBus,
    pub mcp_servers: Vec<McpServerConfig>,
    pub lsp_manager: Option<Arc<LspManager>>,
    pub diagnostics_cache: Option<DiagnosticsCache>,
    pub sidecar: Option<ManagedSidecar>,
    pub hardware: Option<HardwareProfile>,
    pub system_prompt_extra: Option<String>,
    pub prompt_patterns: Vec<String>,
    pub pty_rows: u16,
    pub pty_cols: u16,
    pub log_path_override: Option<PathBuf>,
    /// Prior persisted messages for lossless session respawn hydration.
    pub initial_history: Vec<PersistedMessage>,
    /// Persisted external session ID (e.g. ACP `sessionId`) to attempt native `session/load` resume.
    pub resume_session_id: Option<String>,
    /// Effective tool permission policy (global + `.tylos/project.toml`).
    pub permission_policy: PermissionPolicyConfig,
    /// Optional model ID override selected by the user (applied via ACP `session/set_model`,
    /// CLI `--model`, or Native LLM config).
    pub model_override: Option<String>,
    /// Number of existing checkpoints already recorded on this task (prevents turn index collisions on respawn).
    pub initial_checkpoint_count: usize,
    /// Optional currently active file in the IDE editor (activates nested monorepo `AGENTS.md` / `.mdc` rules).
    pub active_file: Option<PathBuf>,
}

impl AgentSessionContext {
    pub fn new(
        task_id: impl Into<String>,
        thread_id: impl Into<String>,
        workspace_root: PathBuf,
        profile: AgentProfile,
        event_bus: AgentEventBus,
    ) -> Self {
        Self {
            task_id: task_id.into(),
            thread_id: thread_id.into(),
            workspace_root,
            workspace_roots: Vec::new(),
            workspace_name: None,
            profile,
            event_bus,
            mcp_servers: Vec::new(),
            lsp_manager: None,
            diagnostics_cache: None,
            sidecar: None,
            hardware: None,
            system_prompt_extra: None,
            prompt_patterns: Vec::new(),
            pty_rows: 32,
            pty_cols: 120,
            log_path_override: None,
            initial_history: Vec::new(),
            resume_session_id: None,
            permission_policy: PermissionPolicyConfig::default(),
            model_override: None,
            initial_checkpoint_count: 0,
            active_file: None,
        }
    }
}

/// Formats a concise multi-root workspace context preamble when a workspace spans multiple folders.
pub fn format_multi_root_workspace_preamble(
    workspace_name: Option<&str>,
    roots: &[PathBuf],
) -> Option<String> {
    if roots.len() <= 1 {
        return None;
    }
    let name = workspace_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Multi-root Workspace");
    let mut out = format!(
        "<workspace_context>\nActive multi-root workspace: {name} ({} folders):\n",
        roots.len()
    );
    for root in roots {
        let label = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("folder");
        out.push_str(&format!("- {label}: {}\n", root.display()));
    }
    out.push_str("</workspace_context>");
    Some(out)
}

/// Formats prior persisted conversation turns into a bounded `<conversation_history>` block
/// used when resuming an older thread or handing off an imported external conversation across agents.
pub fn format_conversation_history_recap(
    history: &[PersistedMessage],
    max_chars: usize,
) -> Option<String> {
    let mut system_blocks: Vec<String> = Vec::new();
    let mut turns: Vec<(bool, String)> = Vec::new();

    for msg in history {
        let body = msg.content.trim();
        if body.is_empty() && msg.attachments.is_empty() {
            continue;
        }
        match msg.role {
            PersistedMessageRole::System => {
                let truncated: String = body.chars().take(4_500).collect();
                let mut entry = format!("[Context]: {truncated}");
                if body.chars().count() > 4_500 {
                    entry.push_str("...");
                }
                system_blocks.push(entry);
            }
            PersistedMessageRole::User | PersistedMessageRole::Assistant => {
                let is_user = msg.role == PersistedMessageRole::User;
                let role = if is_user { "User" } else { "Assistant" };
                let mut entry = format!("[{role}]: ");
                if !body.is_empty() {
                    let truncated: String = body.chars().take(1_600).collect();
                    entry.push_str(&truncated);
                    if body.chars().count() > 1_600 {
                        entry.push_str("...");
                    }
                }
                if !msg.attachments.is_empty() {
                    let names: Vec<String> = msg
                        .attachments
                        .iter()
                        .map(|a| format!("{} ({})", a.label, a.path.display()))
                        .collect();
                    if !body.is_empty() {
                        entry.push(' ');
                    }
                    entry.push_str(&format!("[Attachments: {}]", names.join(", ")));
                }
                turns.push((is_user, entry));
            }
            PersistedMessageRole::Tool => continue,
        }
    }
    if turns.is_empty() && system_blocks.is_empty() {
        return None;
    }

    // Reserve up to 40% of budget for imported system artifacts/summaries, and preserve the
    // opening user goal + most recent conversation turns within the remaining budget.
    let mut sections: Vec<String> = Vec::new();
    let mut used = 0usize;

    let sys_budget = if turns.is_empty() {
        max_chars
    } else {
        (max_chars * 2 / 5).max(3_000)
    };
    let mut sys_used = 0usize;
    for blk in system_blocks {
        let len = blk.chars().count() + 1;
        if sys_used + len > sys_budget && sys_used > 0 {
            break;
        }
        sys_used += len;
        used += len;
        sections.push(blk);
    }

    if !turns.is_empty() {
        let turn_budget = max_chars.saturating_sub(used).max(2_000);
        let mut turn_used = 0usize;
        let first_user_idx = turns.iter().position(|(is_u, _)| *is_u);
        let kept_first = first_user_idx.and_then(|idx| {
            let entry = &turns[idx].1;
            let len = entry.chars().count() + 1;
            if turns.len() > 1 && len < turn_budget / 3 {
                turn_used += len;
                Some((idx, entry.clone()))
            } else {
                None
            }
        });
        let kept_first_idx = kept_first.as_ref().map(|(i, _)| *i);

        let mut kept_tail: Vec<String> = Vec::new();
        for (idx, (_, turn)) in turns.iter().enumerate().rev() {
            if kept_first_idx == Some(idx) {
                continue;
            }
            let len = turn.chars().count() + 1;
            if turn_used + len > turn_budget && !kept_tail.is_empty() {
                break;
            }
            turn_used += len;
            kept_tail.push(turn.clone());
        }
        kept_tail.reverse();

        if let Some((_, first_entry)) = kept_first {
            sections.push(first_entry);
            if kept_tail.len() + 1 < turns.len() {
                sections.push("...[earlier intermediate turns omitted]...".to_string());
            }
        }
        sections.extend(kept_tail);
    }

    Some(format!(
        "<conversation_history>\nContinue this conversation seamlessly using the prior turns and imported context below:\n{}\n</conversation_history>",
        sections.join("\n")
    ))
}

/// Control handle for a live agent session regardless of tier.
pub trait AgentSessionHandle: Send + Sync {
    fn task_id(&self) -> &str;
    fn thread_id(&self) -> &str;
    fn tier(&self) -> AgentTier;

    fn send_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Sends a prompt together with optional persisted image/media attachments.
    /// Tiers supporting native multimodal blocks (such as ACP with `promptCapabilities.image`)
    /// override this method; other tiers fall back to referencing the saved file paths.
    fn send_prompt_with_attachments<'a>(
        &'a self,
        prompt: &'a str,
        attachments: &'a [PersistedAttachment],
    ) -> BoxFuture<'a, Result<()>> {
        if attachments.is_empty() {
            return self.send_prompt(prompt);
        }
        let mut combined = prompt.to_string();
        if !combined.is_empty() {
            combined.push_str("\n\n");
        }
        combined.push_str("Attached image(s):\n");
        for att in attachments {
            combined.push_str(&format!("- {} ({})\n", att.label, att.path.display()));
        }
        Box::pin(async move { self.send_prompt(&combined).await })
    }

    /// External protocol session ID (such as ACP `sessionId`) persisted for cross-restart resume.
    fn external_session_id(&self) -> Option<String> {
        None
    }

    /// Switches the active model on a live session when supported (e.g. ACP `session/set_model`).
    fn set_model<'a>(&'a self, _model_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Switches the interaction mode (`agent` / `plan` / `ask`) on a live session when supported (e.g. ACP `session/set_mode`).
    fn set_mode<'a>(&'a self, _mode_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Compacts conversation history to free up context tokens.
    /// Native AI sessions compact their live message buffer directly; ACP/PTY sessions return `Ok(None)`
    /// or a summary string when supported.
    fn compact_context<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    fn respond_permission<'a>(
        &'a self,
        request_id: &'a str,
        decision: PermissionDecision,
    ) -> BoxFuture<'a, Result<()>>;

    fn send_raw_pty<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<()>>;

    fn pty_session(&self) -> Option<Arc<TerminalSession>> {
        None
    }

    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<()>>;
    fn stop<'a>(&'a self) -> BoxFuture<'a, Result<()>>;
    fn status(&self) -> AgentStatus;
}

/// Captures a best-effort shadow-git pre-turn checkpoint across any agent tier (ACP, PTY, Native).
/// If `workspace_root` itself is a Git repo, snapshots it directly; otherwise checks the first
/// immediate Git sub-repo inside a multi-root workspace. Emits `AgentEvent::CheckpointCreated`.
pub async fn capture_pre_turn_checkpoint(
    workspace_root: PathBuf,
    extra_roots: Vec<PathBuf>,
    task_id: String,
    thread_id: String,
    turn_no: u32,
    prompt: &str,
    event_bus: &AgentEventBus,
) -> Option<GitCheckpoint> {
    let git_target = if workspace_root.join(".git").exists() {
        Some(workspace_root)
    } else {
        extra_roots
            .into_iter()
            .find(|r| r.join(".git").exists())
    }?;

    let label: String = prompt
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Turn")
        .trim()
        .chars()
        .take(48)
        .collect();
    let tid_cp = task_id.clone();
    let snap = tokio::task::spawn_blocking(move || {
        tylos_git::create_checkpoint(&git_target, &tid_cp, turn_no, &label)
    })
    .await
    .ok()?
    .ok()?;

    let cp = GitCheckpoint {
        id: snap.id,
        turn_index: snap.turn_index as usize,
        tree_sha: snap.tree_sha,
        ref_name: snap.ref_name,
        label: snap.label,
        created_at_unix: snap.created_at_unix,
    };
    event_bus.emit(AgentEvent::CheckpointCreated {
        task_id,
        thread_id,
        checkpoint: cp.clone(),
    });
    Some(cp)
}

/// Factory trait implemented by each of the 3 agent tiers (`Acp`, `ManagedPty`, `NativeAi`).
pub trait AgentDriver: Send + Sync {
    fn tier(&self) -> AgentTier;
    fn start_session<'a>(
        &'a self,
        ctx: AgentSessionContext,
    ) -> BoxFuture<'a, Result<Arc<dyn AgentSessionHandle>>>;
}
