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
                let truncated: String = body.chars().take(8_000).collect();
                let mut entry = format!("[Context]: {truncated}");
                if body.chars().count() > 8_000 {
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

/// Builds a synthetic in-memory `System` context message summarizing structured task plans
/// and companion artifacts (such as Antigravity `implementation_plan.md` / `walkthrough.md`
/// or Cursor `.plan.md`) so resumed or cross-agent sessions inherit full plan/artifact context
/// without polluting the visible chat transcript.
pub fn build_artifacts_and_plan_handoff_message(
    plan_steps: &[PlanStep],
    artifacts: &[TaskArtifact],
    max_chars: usize,
) -> Option<PersistedMessage> {
    if plan_steps.is_empty() && artifacts.is_empty() {
        return None;
    }

    let mut sections: Vec<String> = Vec::new();
    let mut used = 0usize;

    if !plan_steps.is_empty() {
        let mut plan_buf = String::from("## Active Plan Checklist\n");
        for step in plan_steps.iter().take(40) {
            let mark = match step.status {
                tylos_workspace::PlanStepStatus::Done => "x",
                tylos_workspace::PlanStepStatus::InProgress => "/",
                tylos_workspace::PlanStepStatus::Failed => "!",
                tylos_workspace::PlanStepStatus::Skipped => "-",
                tylos_workspace::PlanStepStatus::Pending => " ",
            };
            plan_buf.push_str(&format!("- [{mark}] {}\n", step.title));
        }
        used += plan_buf.chars().count();
        sections.push(plan_buf.trim_end().to_string());
    }

    if !artifacts.is_empty() {
        let remaining_total = max_chars.saturating_sub(used);
        let per_art_budget = (remaining_total / artifacts.len().max(1)).max(1_200);
        let mut art_buf = String::from("## Task Artifacts\n");
        for art in artifacts {
            if used >= max_chars {
                break;
            }
            let budget = max_chars.saturating_sub(used).min(per_art_budget);
            if budget < 200 {
                break;
            }
            let path_note = art
                .file_path
                .as_deref()
                .filter(|p| !p.trim().is_empty())
                .map(|p| format!(" (source file: `{p}`)"))
                .unwrap_or_default();
            let trimmed = art.content_markdown.trim();
            let snippet: String = trimmed.chars().take(budget.saturating_sub(120)).collect();
            let clipped = trimmed.chars().count() > budget.saturating_sub(120);
            art_buf.push_str(&format!("\n### {}{path_note}\n{snippet}", art.title));
            if clipped {
                art_buf.push_str("\n...[truncated for prompt budget; read the source file for full details]");
            }
            art_buf.push('\n');
            used += snippet.chars().count() + art.title.len() + path_note.len() + 40;
        }
        sections.push(art_buf.trim_end().to_string());
    }

    let body = sections.join("\n\n").trim().to_string();
    if body.is_empty() {
        return None;
    }

    Some(PersistedMessage {
        id: "sys-artifacts-handoff".to_string(),
        role: PersistedMessageRole::System,
        content: body,
        thinking: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        timestamp_unix: 0,
    })
}

/// Result of scanning and stripping hidden/invisible prompt-injection Unicode characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenCharSanitizeResult {
    pub cleaned: String,
    pub removed_count: usize,
    pub kinds: Vec<&'static str>,
}

/// Strips hidden Unicode tag characters, zero-width joiners/spaces, Bidi direction overrides,
/// and stray variation selectors that can conceal hidden prompt-injection instructions.
pub fn sanitize_hidden_unicode(input: &str) -> HiddenCharSanitizeResult {
    let mut cleaned = String::with_capacity(input.len());
    let mut removed_count = 0usize;
    let mut has_tag = false;
    let mut has_zero_width = false;
    let mut has_bidi = false;
    let mut has_var_sel = false;

    for ch in input.chars() {
        let cp = ch as u32;
        if (0xE0000..=0xE007F).contains(&cp) {
            has_tag = true;
            removed_count += 1;
            continue;
        }
        if matches!(cp, 0x200B | 0x200C | 0x200D | 0x2060 | 0xFEFF | 0x00AD) {
            has_zero_width = true;
            removed_count += 1;
            continue;
        }
        if (0x202A..=0x202E).contains(&cp) || (0x2066..=0x2069).contains(&cp) {
            has_bidi = true;
            removed_count += 1;
            continue;
        }
        if (0xE0100..=0xE01EF).contains(&cp) {
            has_var_sel = true;
            removed_count += 1;
            continue;
        }
        cleaned.push(ch);
    }

    let mut kinds = Vec::new();
    if has_tag {
        kinds.push("Unicode tags");
    }
    if has_zero_width {
        kinds.push("zero-width characters");
    }
    if has_bidi {
        kinds.push("text direction controls");
    }
    if has_var_sel {
        kinds.push("stray variation selectors");
    }

    HiddenCharSanitizeResult {
        cleaned,
        removed_count,
        kinds,
    }
}

/// Structured rate-limit / quota exhaustion notice detected from an agent error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitDetection {
    pub summary: String,
    pub suggested_retry_secs: u64,
}

/// Detects whether an agent error string indicates an API rate limit or quota exhaustion.
pub fn detect_rate_limit_error(err_text: &str) -> Option<RateLimitDetection> {
    let lower = err_text.to_ascii_lowercase();
    let is_limit = lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota exceeded")
        || lower.contains("usage limit")
        || lower.contains("too many requests")
        || lower.contains("exhausted")
        || lower.contains("capacity limit")
        || lower.contains("overloaded_error");
    if !is_limit {
        return None;
    }
    let suggested_retry_secs = if lower.contains("hour") {
        1800
    } else if lower.contains("minute") {
        300
    } else {
        120
    };
    let summary: String = err_text.trim().chars().take(180).collect();
    Some(RateLimitDetection {
        summary,
        suggested_retry_secs,
    })
}

/// Context fidelity mode when handing off a chat session to a different AI agent family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffContextMode {
    /// Concise goal + latest status + artifacts (fast, lower token cost).
    LatestStatus,
    /// Full prior conversation transcript preserved verbatim.
    FullTranscript,
}

/// Prepares seeded messages for handing off a conversation from one agent to another.
pub fn build_cross_agent_handoff_messages(
    source_agent_label: &str,
    title: &str,
    messages: &[PersistedMessage],
    mode: HandoffContextMode,
    now_unix: u64,
) -> Vec<PersistedMessage> {
    match mode {
        HandoffContextMode::FullTranscript => {
            let mut out = Vec::with_capacity(messages.len() + 1);
            out.push(PersistedMessage {
                id: format!("handoff-sys-{now_unix}"),
                role: PersistedMessageRole::System,
                content: format!(
                    "Cross-agent handoff from {source_agent_label} ('{title}'). Continue seamlessly from the full prior transcript below without repeating completed work."
                ),
                thinking: None,
                tool_calls: Vec::new(),
                attachments: Vec::new(),
                timestamp_unix: now_unix,
            });
            out.extend(messages.iter().cloned());
            out
        }
        HandoffContextMode::LatestStatus => {
            let recap = format_conversation_history_recap(messages, 8_000).unwrap_or_else(|| {
                format!("Prior session '{title}' from {source_agent_label}.")
            });
            vec![PersistedMessage {
                id: format!("handoff-sys-{now_unix}"),
                role: PersistedMessageRole::System,
                content: format!(
                    "Cross-agent handoff from {source_agent_label} ('{title}', Latest Status summary):\n\n{recap}"
                ),
                thinking: None,
                tool_calls: Vec::new(),
                attachments: Vec::new(),
                timestamp_unix: now_unix,
            }]
        }
    }
}

/// Structured interactive question block parsed from assistant markdown (` ```tylos-question `).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredQuestionItem {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
}

/// Extracts structured multiple-choice questions emitted inside fenced `tylos-question` JSON blocks.
pub fn parse_structured_questions(markdown: &str) -> Vec<StructuredQuestionItem> {
    let mut out = Vec::new();
    let mut rest = markdown;
    while let Some(idx) = rest.find("```tylos-question") {
        let after_tag = &rest[idx + "```tylos-question".len()..];
        let Some(nl) = after_tag.find('\n') else {
            break;
        };
        let body_start = &after_tag[nl + 1..];
        let Some(end) = body_start.find("```") else {
            break;
        };
        let json_str = body_start[..end].trim();
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) {
            if let Ok(list) = serde_json::from_value::<Vec<StructuredQuestionItem>>(val.clone()) {
                out.extend(list.into_iter().filter(|q| !q.question.trim().is_empty() && !q.options.is_empty()));
            } else if let Some(arr) = val.get("questions")
                && let Ok(list) = serde_json::from_value::<Vec<StructuredQuestionItem>>(arr.clone())
            {
                out.extend(list.into_iter().filter(|q| !q.question.trim().is_empty() && !q.options.is_empty()));
            } else if let Ok(single) = serde_json::from_value::<StructuredQuestionItem>(val)
                && !single.question.trim().is_empty()
                && !single.options.is_empty()
            {
                out.push(single);
            }
        }
        rest = &body_start[end + 3..];
    }
    out
}

/// Inline visual directive (`::tylos-visual{file="..." title="..."}` or `::orca-visual{...}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineVisualDirective {
    pub file: String,
    pub title: String,
}

/// Parses inline visual directives outside fenced code blocks.
pub fn parse_inline_visual_directives(markdown: &str) -> Vec<InlineVisualDirective> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let body = trimmed
            .strip_prefix("::tylos-visual{")
            .or_else(|| trimmed.strip_prefix("::orca-visual{"))
            .and_then(|s| s.strip_suffix('}'));
        let Some(attrs) = body else {
            continue;
        };
        let extract_attr = |key: &str| -> Option<String> {
            let needle = format!("{key}=\"");
            let start = attrs.find(&needle)? + needle.len();
            let rest = &attrs[start..];
            let end = rest.find('"')?;
            Some(rest[..end].trim().to_string())
        };
        if let Some(file) = extract_attr("file").filter(|f| !f.is_empty()) {
            let title = extract_attr("title")
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| file.clone());
            out.push(InlineVisualDirective { file, title });
        }
    }
    out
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

    /// Injects a live steering instruction into a currently running turn without cancelling it.
    /// Returns `Ok(true)` if the tier accepted live mid-turn steering, or `Ok(false)` if not supported.
    fn steer_prompt<'a>(&'a self, _prompt: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_hidden_unicode_prompt_injection_chars() {
        let raw = "Hello\u{200B} world\u{202E}!\u{E0041}ok";
        let res = sanitize_hidden_unicode(raw);
        assert_eq!(res.cleaned, "Hello world!ok");
        assert_eq!(res.removed_count, 3);
        assert!(res.kinds.contains(&"zero-width characters"));
        assert!(res.kinds.contains(&"text direction controls"));
        assert!(res.kinds.contains(&"Unicode tags"));
    }

    #[test]
    fn detects_rate_limit_and_parses_questions_and_visuals() {
        assert!(detect_rate_limit_error("HTTP 429 Too Many Requests: quota exceeded").is_some());
        assert!(detect_rate_limit_error("Syntax error on line 4").is_none());

        let md = "Choose approach:\n```tylos-question\n{\"question\":\"Pick DB\",\"options\":[\"SQLite\",\"Postgres\"]}\n```\n::tylos-visual{file=\"chart.html\" title=\"Latency Chart\"}\n";
        let qs = parse_structured_questions(md);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].question, "Pick DB");
        assert_eq!(qs[0].options, vec!["SQLite", "Postgres"]);

        let vis = parse_inline_visual_directives(md);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].file, "chart.html");
        assert_eq!(vis[0].title, "Latency Chart");
    }
}
