//! Tier 3 Native AI agent driver connecting `tylos_ai::run_agent_loop`,
//! `BuiltinWorkspaceTools`, `load_project_rules`, and live MCP tool executors.

use crate::driver::{
    AgentDriver, AgentEvent, AgentEventBus, AgentSessionContext, AgentSessionHandle, AgentStatus,
    AgentTier, BoxFuture, PermissionDecision, ToolCallStatus,
};
use crate::mcp::{McpClient, McpToolExecutor};
use anyhow::{Result, bail};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use tokio::sync::{Mutex, oneshot};
use tylos_ai::{
    AgentCancellation, AgentLoopConfig, AgentLoopEvent, ApprovalDecision, BuiltinWorkspaceTools,
    ChatMessage, CompositeToolExecutor, LlmProviderConfig, PermissionGate, ToolCallRequest,
    ToolExecutor, run_agent_loop,
};
use tylos_workspace::{
    GitCheckpoint, HookEventKind, McpServerConfig, PersistedMessageRole, ProjectConfig,
    discover_skills, format_skills_catalog_prompt, load_effective_rules, run_lifecycle_hooks,
};

fn encode_status(s: AgentStatus) -> u8 {
    match s {
        AgentStatus::Working => 0,
        AgentStatus::WaitingForInput => 1,
        AgentStatus::Idle => 2,
        AgentStatus::Exited => 3,
        AgentStatus::Failed => 4,
    }
}

fn decode_status(v: u8) -> AgentStatus {
    match v {
        0 => AgentStatus::Working,
        1 => AgentStatus::WaitingForInput,
        2 => AgentStatus::Idle,
        3 => AgentStatus::Exited,
        _ => AgentStatus::Failed,
    }
}

/// Tier 3 Native AI driver backed by `tylos_ai::run_agent_loop`.
#[derive(Debug, Default, Clone)]
pub struct NativeAgentDriver;

impl NativeAgentDriver {
    pub fn new() -> Self {
        Self
    }
}

impl AgentDriver for NativeAgentDriver {
    fn tier(&self) -> AgentTier {
        AgentTier::NativeAi
    }

    fn start_session<'a>(
        &'a self,
        ctx: AgentSessionContext,
    ) -> BoxFuture<'a, Result<Arc<dyn AgentSessionHandle>>> {
        Box::pin(async move {
            let handle = NativeSessionHandle::start(ctx).await?;
            Ok(handle as Arc<dyn AgentSessionHandle>)
        })
    }
}

struct EventBusPermissionGate {
    task_id: String,
    thread_id: String,
    event_bus: AgentEventBus,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>>,
    status: Arc<AtomicU8>,
    seq: AtomicU64,
}

impl PermissionGate for EventBusPermissionGate {
    fn request_approval<'a>(
        &'a self,
        call: &'a ToolCallRequest,
        cancel: &'a AgentCancellation,
    ) -> tylos_ai::BoxFuture<'a, Result<ApprovalDecision>> {
        Box::pin(async move {
            let req_num = self.seq.fetch_add(1, Ordering::Relaxed);
            let request_id = format!("native-perm-{req_num}");
            let (tx, rx) = oneshot::channel();
            self.pending.lock().await.insert(request_id.clone(), tx);

            self.status
                .store(encode_status(AgentStatus::WaitingForInput), Ordering::SeqCst);
            self.event_bus
                .set_status(
                    &self.task_id,
                    &self.thread_id,
                    AgentStatus::WaitingForInput,
                    Some(format!("approval required for {}", call.name)),
                )
                .await;

            self.event_bus.emit(AgentEvent::PermissionRequired {
                task_id: self.task_id.clone(),
                thread_id: self.thread_id.clone(),
                request_id: request_id.clone(),
                tool_name: call.name.clone(),
                description: format!("Approve tool '{}' execution", call.name),
                arguments_json: call.arguments_json.clone(),
            });

            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.pending.lock().await.remove(&request_id);
                    PermissionDecision::Reject
                }
                res = rx => {
                    res.unwrap_or(PermissionDecision::Reject)
                }
            };

            if decode_status(self.status.load(Ordering::SeqCst)) == AgentStatus::WaitingForInput {
                self.status
                    .store(encode_status(AgentStatus::Working), Ordering::SeqCst);
                self.event_bus
                    .set_status(
                        &self.task_id,
                        &self.thread_id,
                        AgentStatus::Working,
                        Some("permission resolved".to_string()),
                    )
                    .await;
            }

            Ok(match decision {
                PermissionDecision::ApproveOnce => ApprovalDecision::AllowOnce,
                PermissionDecision::ApproveAlways => ApprovalDecision::AllowAlways,
                PermissionDecision::Reject => {
                    ApprovalDecision::Deny("Rejected by user".to_string())
                }
            })
        })
    }
}

/// Live handle to a Tier 3 Native AI session.
pub struct NativeSessionHandle {
    task_id: String,
    thread_id: String,
    workspace_root: std::path::PathBuf,
    provider: std::sync::RwLock<LlmProviderConfig>,
    loop_config: AgentLoopConfig,
    event_bus: AgentEventBus,
    executor: Arc<CompositeToolExecutor>,
    mcp_clients: Vec<Arc<McpClient>>,
    permission_gate: EventBusPermissionGate,
    pending_permissions: Arc<Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>>,
    messages: Mutex<Vec<ChatMessage>>,
    checkpoint_turn: AtomicU64,
    prompt_lock: Mutex<()>,
    active_cancel: Mutex<AgentCancellation>,
    cancel_slot: Arc<std::sync::RwLock<AgentCancellation>>,
    steering_queue: Arc<Mutex<Vec<String>>>,
    mode: Arc<std::sync::RwLock<String>>,
    status: Arc<AtomicU8>,
    stopped: AtomicBool,
}

impl NativeSessionHandle {
    pub async fn start(ctx: AgentSessionContext) -> Result<Arc<Self>> {
        let mut provider = ctx.profile.llm_config.clone().unwrap_or_default();
        if let Some(model_id) = ctx
            .model_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            provider.model = model_id.to_string();
        }

        // Merge global MCP servers with per-project `.tylos/project.toml` MCP servers.
        // Project-level entries take precedence over global entries with the same name
        // (including `enabled = false` to disable a global server for this project).
        let mut merged_mcp: Vec<McpServerConfig> = ctx.mcp_servers.clone();
        let proj_cfg = ProjectConfig::load_for_project(&ctx.workspace_root).ok();
        if let Some(ref cfg) = proj_cfg {
            for srv in &cfg.mcp_servers {
                if let Some(existing) = merged_mcp.iter_mut().find(|e| e.name == srv.name) {
                    *existing = srv.clone();
                } else {
                    merged_mcp.push(srv.clone());
                }
            }
        }
        let mut effective_policy = ctx.permission_policy.clone();
        if let Some(ref cfg) = proj_cfg
            && let Some(ref proj_policy) = cfg.permission_policy
        {
            effective_policy = proj_policy.clone();
        }

        let mut mcp_clients = Vec::new();
        let mut external_executors: Vec<Arc<dyn ToolExecutor>> = Vec::new();
        for cfg in merged_mcp.into_iter().filter(|m| m.enabled) {
            match McpClient::connect_from_config_in_workspace(&cfg, Some(ctx.workspace_root.clone())).await {
                Ok(client) => match McpToolExecutor::from_client(Arc::clone(&client), true).await {
                    Ok(exec) => {
                        mcp_clients.push(client);
                        external_executors.push(Arc::new(exec));
                    }
                    Err(err) => {
                        tracing::warn!(mcp = %cfg.name, error = %err, "failed to list MCP tools");
                        let _ = client.close().await;
                    }
                },
                Err(err) => {
                    tracing::warn!(mcp = %cfg.name, error = %err, "failed to connect MCP server");
                }
            }
        }

        let mut extra_read_roots = Vec::new();
        if let Some(home) = dirs::home_dir() {
            for rel in [
                home.join(".tylos").join("skills"),
                home.join(".agents").join("skills"),
                home.join(".claude").join("skills"),
                home.join(".gemini").join("config").join("skills"),
            ] {
                if rel.exists() {
                    extra_read_roots.push(rel);
                }
            }
        }
        let att_dir = tylos_workspace::attachments_dir();
        if att_dir.exists() {
            extra_read_roots.push(att_dir);
        }
        let cancel_slot = Arc::new(std::sync::RwLock::new(AgentCancellation::new()));
        let steering_queue = Arc::new(Mutex::new(Vec::new()));
        let mode = Arc::new(std::sync::RwLock::new("agent".to_string()));
        let builtin = Arc::new(
            BuiltinWorkspaceTools::new(
                ctx.workspace_root.clone(),
                ctx.lsp_manager.clone(),
                ctx.diagnostics_cache.clone(),
                Arc::new(Mutex::new(HashSet::new())),
            )
            .with_task_id(&ctx.task_id)
            .with_subagent_provider(provider.clone())
            .with_parent_cancel_slot(Arc::clone(&cancel_slot))
            .with_session_search(Arc::new(crate::session_search::search_past_sessions_for_agent))
            .with_extra_roots(ctx.workspace_roots.clone(), extra_read_roots),
        );
        let executor = Arc::new(CompositeToolExecutor::with_builtin_and_external(
            builtin,
            external_executors,
        ));

        // Load project + global rules (`~/.tylos/rules.md`, `AGENTS.md`, `CLAUDE.md`, `.tylos/rules.md`,
        // `.cursorrules`, `.cursor/rules/*.{md,mdc}`, `.agents/rules/*.md`, `.tylos/MEMORY.md`)
        // and discover workspace/global skills (`SKILL.md`).
        let rules = load_effective_rules(&ctx.workspace_root, ctx.active_file.as_deref(), true);
        let skills = discover_skills(&ctx.workspace_root);
        let skills_prompt = format_skills_catalog_prompt(&skills);
        let mut system_prompt = format!(
            "You are Tylos Native Agent operating inside workspace '{}'. Use the provided workspace and MCP tools carefully and verify edits.",
            ctx.workspace_root.display()
        );
        if let Some(ws_preamble) = crate::driver::format_multi_root_workspace_preamble(
            ctx.workspace_name.as_deref(),
            &ctx.workspace_roots,
        ) {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&ws_preamble);
        }
        if let Some(extra) = ctx
            .system_prompt_extra
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(extra);
        }
        if !rules.is_empty() {
            system_prompt.push_str("\n\n## Project Rules\n");
            system_prompt.push_str(&rules.combined_system_prompt);
        }
        if !skills_prompt.is_empty() {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&skills_prompt);
        }

        let pending_permissions = Arc::new(Mutex::new(HashMap::new()));
        let status = Arc::new(AtomicU8::new(encode_status(AgentStatus::Idle)));
        let permission_gate = EventBusPermissionGate {
            task_id: ctx.task_id.clone(),
            thread_id: ctx.thread_id.clone(),
            event_bus: ctx.event_bus.clone(),
            pending: Arc::clone(&pending_permissions),
            status: Arc::clone(&status),
            seq: AtomicU64::new(1),
        };

        let always_allowed_tools = Arc::new(Mutex::new(HashSet::new()));
        let loop_config = AgentLoopConfig {
            max_turns: 40,
            permission_policy: effective_policy,
            sidecar: ctx.sidecar,
            hardware: ctx.hardware,
            always_allowed_tools: Some(always_allowed_tools),
            workspace_root: Some(ctx.workspace_root.clone()),
            execution_mode: Some(Arc::clone(&mode)),
            steering_queue: Some(Arc::clone(&steering_queue)),
            ..Default::default()
        };

        // Merge any imported system context (e.g. Antigravity Brain artifacts, compacted summaries,
        // or Claude project memory) directly into the leading system prompt so every LLM provider
        // receives it cleanly and retains it across conversation compaction.
        let mut imported_system_sections: Vec<String> = Vec::new();
        for hist in &ctx.initial_history {
            if hist.role == PersistedMessageRole::System && !hist.content.trim().is_empty() {
                imported_system_sections.push(hist.content.trim().to_string());
            }
        }
        if !imported_system_sections.is_empty() {
            system_prompt.push_str("\n\n# Imported Prior Conversation Context & Artifacts\n");
            let joined = imported_system_sections.join("\n\n---\n\n");
            let bounded: String = joined.chars().take(16_000).collect();
            system_prompt.push_str(&bounded);
        }

        // Re-hydrate prior conversation messages when respawning an existing or imported thread.
        let mut initial_conversation = vec![ChatMessage::system(system_prompt)];
        for hist in &ctx.initial_history {
            match hist.role {
                PersistedMessageRole::User if !hist.content.trim().is_empty() => {
                    initial_conversation.push(ChatMessage::user(hist.content.clone()));
                }
                PersistedMessageRole::Assistant if !hist.content.trim().is_empty() => {
                    initial_conversation.push(ChatMessage::assistant(hist.content.clone()));
                }
                _ => {}
            }
        }

        ctx.event_bus
            .set_status(
                &ctx.task_id,
                &ctx.thread_id,
                AgentStatus::Idle,
                Some("Native agent session ready".to_string()),
            )
            .await;

        Ok(Arc::new(Self {
            task_id: ctx.task_id,
            thread_id: ctx.thread_id,
            workspace_root: ctx.workspace_root,
            provider: std::sync::RwLock::new(provider),
            loop_config,
            event_bus: ctx.event_bus,
            executor,
            mcp_clients,
            permission_gate,
            pending_permissions,
            messages: Mutex::new(initial_conversation),
            checkpoint_turn: AtomicU64::new((ctx.initial_checkpoint_count as u64).saturating_add(1)),
            prompt_lock: Mutex::new(()),
            active_cancel: Mutex::new(AgentCancellation::new()),
            cancel_slot,
            steering_queue,
            mode,
            status,
            stopped: AtomicBool::new(false),
        }))
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.executor
            .list_tools()
            .into_iter()
            .map(|t| t.name)
            .collect()
    }

    async fn set_status(&self, next: AgentStatus, reason: Option<String>) {
        self.status.store(encode_status(next), Ordering::SeqCst);
        self.event_bus
            .set_status(&self.task_id, &self.thread_id, next, reason)
            .await;
    }
}

impl AgentSessionHandle for NativeSessionHandle {
    fn task_id(&self) -> &str {
        &self.task_id
    }

    fn thread_id(&self) -> &str {
        &self.thread_id
    }

    fn tier(&self) -> AgentTier {
        AgentTier::NativeAi
    }

    fn send_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<()>> {
        self.send_prompt_with_attachments(prompt, &[])
    }

    fn steer_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<bool>> {
        let msg = prompt.trim().to_string();
        Box::pin(async move {
            if msg.is_empty() || self.stopped.load(Ordering::SeqCst) {
                return Ok(false);
            }
            self.steering_queue.lock().await.push(msg);
            Ok(true)
        })
    }

    fn send_prompt_with_attachments<'a>(
        &'a self,
        prompt: &'a str,
        attachments: &'a [tylos_workspace::PersistedAttachment],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _turn_guard = self.prompt_lock.lock().await;
            if self.stopped.load(Ordering::SeqCst) {
                bail!("Native agent session is already stopped");
            }

            let cancel = AgentCancellation::new();
            *self.active_cancel.lock().await = cancel.clone();
            if let Ok(mut slot) = self.cancel_slot.write() {
                *slot = cancel.clone();
            }

            // Capture a best-effort shadow-git checkpoint before running the turn so users
            // can 1-click rewind any unwanted edits without affecting real git staging.
            if self.workspace_root.join(".git").exists() {
                let turn_no = self.checkpoint_turn.fetch_add(1, Ordering::Relaxed) as u32;
                let ws_root = self.workspace_root.clone();
                let tid_cp = self.task_id.clone();
                let label: String = prompt.lines().next().unwrap_or("Turn").chars().take(48).collect();
                if let Ok(Ok(snap)) = tokio::task::spawn_blocking(move || {
                    tylos_git::create_checkpoint(&ws_root, &tid_cp, turn_no, &label)
                })
                .await
                {
                    self.event_bus.emit(AgentEvent::CheckpointCreated {
                        task_id: self.task_id.clone(),
                        thread_id: self.thread_id.clone(),
                        checkpoint: GitCheckpoint {
                            id: snap.id,
                            turn_index: snap.turn_index as usize,
                            tree_sha: snap.tree_sha,
                            ref_name: snap.ref_name,
                            label: snap.label,
                            created_at_unix: snap.created_at_unix,
                        },
                    });
                }
            }

            // Build candidate history without mutating `self.messages` yet so failed turns
            // or cancellations prior to any assistant response never leave an orphan User turn.
            let mut initial_messages = self.messages.lock().await.clone();
            let mut images = Vec::new();
            let mut fallback_notes = Vec::new();
            for att in attachments {
                if att.mime_type.starts_with("image/")
                    && let Ok(bytes) = std::fs::read(&att.path)
                    && bytes.len() <= 15 * 1024 * 1024
                {
                    use base64::Engine as _;
                    images.push(tylos_ai::ImageAttachment {
                        mime_type: att.mime_type.clone(),
                        base64_data: base64::engine::general_purpose::STANDARD.encode(bytes),
                    });
                } else {
                    fallback_notes.push(format!("- {} ({})", att.label, att.path.display()));
                }
            }
            let effective_prompt = if fallback_notes.is_empty() {
                prompt.to_string()
            } else {
                format!("{prompt}\n\nAttached file(s):\n{}", fallback_notes.join("\n"))
            };
            if images.is_empty() {
                initial_messages.push(ChatMessage::user(effective_prompt));
            } else {
                initial_messages.push(ChatMessage::user_with_images(effective_prompt, images));
            }

            self.set_status(AgentStatus::Working, Some("running agent loop".to_string()))
                .await;

            let mut tool_args_by_id: HashMap<String, String> = HashMap::new();
            let active_provider = self
                .provider
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            let res = run_agent_loop(
                &active_provider,
                initial_messages,
                self.executor.as_ref(),
                &self.permission_gate,
                &cancel,
                &self.loop_config,
                |ev| match ev {
                    AgentLoopEvent::ThinkingDelta(delta) => {
                        self.event_bus.emit(AgentEvent::ThinkingDelta {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            delta,
                        });
                    }
                    AgentLoopEvent::TextDelta(delta) => {
                        self.event_bus.emit(AgentEvent::MarkdownDelta {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            delta,
                        });
                    }
                    AgentLoopEvent::ToolCallStarted {
                        id,
                        name,
                        arguments_json,
                    } => {
                        tool_args_by_id.insert(id.clone(), arguments_json.clone());
                        self.event_bus.emit(AgentEvent::ToolCallUpdate {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            tool_call_id: id,
                            name,
                            arguments_json,
                            status: ToolCallStatus::Running,
                            output: None,
                        });
                    }
                    AgentLoopEvent::ToolCallApprovalRequired { .. } => {}
                    AgentLoopEvent::ToolCallFinished {
                        id,
                        name,
                        output,
                        is_error,
                    } => {
                        let arguments_json = tool_args_by_id
                            .remove(&id)
                            .unwrap_or_else(|| json!({}).to_string());
                        self.event_bus.emit(AgentEvent::ToolCallUpdate {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            tool_call_id: id,
                            name,
                            arguments_json,
                            status: if is_error {
                                ToolCallStatus::Failed
                            } else {
                                ToolCallStatus::Completed
                            },
                            output: Some(output),
                        });
                    }
                    AgentLoopEvent::TurnComplete { .. } => {}
                    AgentLoopEvent::UsageUpdated {
                        input_tokens,
                        cached_input_tokens,
                        output_tokens,
                        reasoning_tokens,
                        estimated_cost_micros_usd,
                    } => {
                        self.event_bus.emit(AgentEvent::UsageUpdated {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            input_tokens,
                            cached_input_tokens,
                            output_tokens,
                            reasoning_tokens,
                            estimated_cost_micros_usd,
                        });
                    }
                    AgentLoopEvent::PlanUpdated(steps) => {
                        self.event_bus.emit(AgentEvent::PlanUpdated {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            steps,
                        });
                    }
                    AgentLoopEvent::ArtifactCreated(artifact) => {
                        self.event_bus.emit(AgentEvent::ArtifactCreated {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            artifact,
                        });
                    }
                    AgentLoopEvent::ContextCompacted {
                        removed_messages,
                        estimated_tokens,
                    } => {
                        self.event_bus.emit(AgentEvent::StatusChanged {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            status: AgentStatus::Working,
                            reason: Some(format!(
                                "Compacted {removed_messages} messages (~{estimated_tokens} tok)"
                            )),
                        });
                    }
                    AgentLoopEvent::Error(message) => {
                        self.event_bus.emit(AgentEvent::Error {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            message,
                        });
                    }
                },
            )
            .await;

            match res {
                Ok(loop_res) => {
                    if !loop_res.cancelled || loop_res.turns_executed > 0 {
                        *self.messages.lock().await = loop_res.messages;
                    }
                    if !self.stopped.load(Ordering::SeqCst) {
                        self.event_bus.emit(AgentEvent::TurnCompleted {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            summary: Some(if loop_res.cancelled {
                                "cancelled".to_string()
                            } else {
                                format!("turns={}", loop_res.turns_executed)
                            }),
                        });
                        self.set_status(AgentStatus::Idle, Some("turn completed".to_string()))
                            .await;
                        let hook_root = self.workspace_root.clone();
                        let hook_payload = json!({
                            "event": "post_turn",
                            "task_id": self.task_id,
                            "thread_id": self.thread_id,
                            "turns_executed": loop_res.turns_executed,
                            "cancelled": loop_res.cancelled,
                        });
                        tokio::task::spawn_blocking(move || {
                            let _ = run_lifecycle_hooks(
                                &hook_root,
                                HookEventKind::PostTurn,
                                None,
                                &hook_payload,
                            );
                        });
                    }
                    Ok(())
                }
                Err(err) => {
                    if !self.stopped.load(Ordering::SeqCst) {
                        self.event_bus.emit(AgentEvent::Error {
                            task_id: self.task_id.clone(),
                            thread_id: self.thread_id.clone(),
                            message: err.to_string(),
                        });
                        self.set_status(AgentStatus::Failed, Some(err.to_string()))
                            .await;
                    }
                    Err(err)
                }
            }
        })
    }

    fn respond_permission<'a>(
        &'a self,
        request_id: &'a str,
        decision: PermissionDecision,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let tx = self
                .pending_permissions
                .lock()
                .await
                .remove(request_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("no pending native permission request '{request_id}'")
                })?;
            let _ = tx.send(decision);
            Ok(())
        })
    }

    fn send_raw_pty<'a>(&'a self, _bytes: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { bail!("raw PTY input is not supported on Tier 3 Native sessions") })
    }

    fn set_model<'a>(&'a self, model_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let trimmed = model_id.trim();
            if trimmed.is_empty() {
                bail!("model_id must not be empty");
            }
            if let Ok(mut guard) = self.provider.write() {
                guard.model = trimmed.to_string();
            }
            Ok(())
        })
    }

    fn set_mode<'a>(&'a self, mode_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let normalized = match mode_id.trim().to_ascii_lowercase().as_str() {
                "plan" => "plan",
                "ask" => "ask",
                _ => "agent",
            };
            if let Ok(mut guard) = self.mode.write() {
                *guard = normalized.to_string();
            }
            Ok(())
        })
    }

    fn compact_context<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            let _turn_guard = self.prompt_lock.lock().await;
            let provider = self
                .provider
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            let mut msgs = self.messages.lock().await;
            let before_tokens = tylos_ai::estimate_messages_tokens(&msgs);
            // Pass a tight threshold (1000 tokens) so explicit `/compact` always compacts middle turns.
            if let Some((removed, after_tokens)) = tylos_ai::compact_conversation_with_llm(
                &provider,
                &mut msgs,
                1000,
                self.loop_config.sidecar.as_ref(),
                self.loop_config.hardware.as_ref(),
            )
            .await
            {
                let summary = format!(
                    "Compacted {removed} older message(s) (~{before_tokens} → ~{after_tokens} est. tokens)."
                );
                self.event_bus.emit(AgentEvent::MarkdownDelta {
                    task_id: self.task_id.clone(),
                    thread_id: self.thread_id.clone(),
                    delta: format!("\n> *{summary}*\n"),
                });
                Ok(Some(summary))
            } else {
                Ok(Some(format!(
                    "Context is already compact ({} messages, ~{before_tokens} est. tokens).",
                    msgs.len()
                )))
            }
        })
    }

    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.active_cancel.lock().await.cancel();
            let mut perms = self.pending_permissions.lock().await;
            for (_, tx) in perms.drain() {
                let _ = tx.send(PermissionDecision::Reject);
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let was_stopped = self.stopped.swap(true, Ordering::SeqCst);
            self.active_cancel.lock().await.cancel();
            let mut perms = self.pending_permissions.lock().await;
            for (_, tx) in perms.drain() {
                let _ = tx.send(PermissionDecision::Reject);
            }
            drop(perms);

            for client in &self.mcp_clients {
                let _ = client.close().await;
            }

            if !was_stopped {
                self.set_status(AgentStatus::Exited, Some("stopped by user".to_string()))
                    .await;
            }
            Ok(())
        })
    }

    fn status(&self) -> AgentStatus {
        decode_status(self.status.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::AgentProfile;
    use std::collections::VecDeque;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tylos_ai::LlmProviderKind;

    async fn spawn_mock_openai_and_mcp(
        llm_responses: Vec<Vec<&'static str>>,
    ) -> (String, String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let llm_port = llm_listener.local_addr().unwrap().port();
        let (req_tx, req_rx) = tokio::sync::mpsc::unbounded_channel();

        tokio::spawn(async move {
            let mut queue: VecDeque<Vec<&'static str>> = llm_responses.into();
            while let Some(chunks) = queue.pop_front() {
                let Ok((mut sock, _)) = llm_listener.accept().await else {
                    break;
                };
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
                let body = String::from_utf8_lossy(&buf[hend.unwrap_or(buf.len())..]).into_owned();
                let _ = req_tx.send(body);

                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                sock.write_all(header.as_bytes()).await.unwrap();
                for chunk in chunks {
                    let frame = format!("{:X}\r\n{}\r\n", chunk.len(), chunk);
                    sock.write_all(frame.as_bytes()).await.unwrap();
                }
                sock.write_all(b"0\r\n\r\n").await.unwrap();
            }
        });

        let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_port = mcp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mcp_listener.accept().await else {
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
                    let body = String::from_utf8_lossy(&buf[hend.unwrap_or(buf.len())..]);
                    let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let Some(id) = req.get("id").cloned() else {
                        let _ = sock.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    };
                    let result = match method {
                        "initialize" => json!({ "protocolVersion": "2024-11-05", "capabilities": { "tools": {} } }),
                        "tools/list" => json!({
                            "tools": [{
                                "name": "lookup",
                                "description": "Lookup key",
                                "inputSchema": { "type": "object", "properties": { "key": { "type": "string" } } }
                            }]
                        }),
                        "tools/call" => {
                            let k = req["params"]["arguments"]["key"].as_str().unwrap_or("");
                            json!({ "content": [{ "type": "text", "text": format!("mcp-val:{k}") }] })
                        }
                        _ => json!({}),
                    };
                    let rpc = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        rpc.len(),
                        rpc
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        (
            format!("http://127.0.0.1:{llm_port}"),
            format!("http://127.0.0.1:{mcp_port}/mcp"),
            req_rx,
        )
    }

    #[tokio::test]
    async fn native_driver_loads_rules_connects_mcp_and_handles_approval() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ws = std::env::temp_dir().join(format!("tylos_native_drv_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "Always follow Tylos safety rule XYZ.").unwrap();

        let turn1 = vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"m1\",\"function\":{\"name\":\"mcp__docs__lookup\",\"arguments\":\"{\\\"key\\\":\\\"alpha\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let turn2 = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Lookup finished cleanly.\"}}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let (llm_url, mcp_url, mut llm_reqs) = spawn_mock_openai_and_mcp(vec![turn1, turn2]).await;

        let profile = AgentProfile {
            id: "tylos-native".to_string(),
            name: "Tylos Native".to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: vec![],
            env: HashMap::new(),
            llm_config: Some(LlmProviderConfig {
                kind: LlmProviderKind::OpenAiCompatible,
                base_url: llm_url,
                api_key: None,
                model: "mock-model".to_string(),
                temperature: Some(0.0),
                max_tokens: None,
                keep_alive_secs: 30,
            }),
            is_builtin: true,
            available_hint: None,
        };

        let bus = AgentEventBus::new(128);
        let mut rx = bus.subscribe();
        let mut ctx = AgentSessionContext::new("task-nat-1", "thread-nat-1", ws.clone(), profile, bus);
        ctx.mcp_servers.push(McpServerConfig {
            name: "docs".to_string(),
            transport: tylos_workspace::McpTransportKind::Http,
            command: None,
            args: vec![],
            env: HashMap::new(),
            url: Some(mcp_url),
            headers: HashMap::new(),
            enabled: true,
        });

        let driver = NativeAgentDriver::new();
        let handle = driver.start_session(ctx).await.unwrap();

        let handle_prompt = Arc::clone(&handle);
        let prompt_fut = tokio::spawn(async move { handle_prompt.send_prompt("Lookup alpha").await });

        let mut saw_markdown = String::new();
        let mut saw_mcp_output = String::new();
        let mut saw_turn_done = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
            match ev {
                AgentEvent::PermissionRequired { request_id, .. } => {
                    handle
                        .respond_permission(&request_id, PermissionDecision::ApproveOnce)
                        .await
                        .unwrap();
                }
                AgentEvent::ToolCallUpdate {
                    status: ToolCallStatus::Completed,
                    output: Some(out),
                    ..
                } => {
                    saw_mcp_output = out;
                }
                AgentEvent::MarkdownDelta { delta, .. } => {
                    saw_markdown.push_str(&delta);
                }
                AgentEvent::TurnCompleted { .. } => {
                    saw_turn_done = true;
                    break;
                }
                _ => {}
            }
        }

        prompt_fut.await.unwrap().unwrap();
        assert!(saw_turn_done);
        assert_eq!(saw_mcp_output, "mcp-val:alpha");
        assert!(saw_markdown.contains("Lookup finished cleanly."));

        let first_req = llm_reqs.recv().await.unwrap();
        assert!(first_req.contains("Tylos safety rule XYZ"));
        assert!(first_req.contains("mcp__docs__lookup"));

        handle.stop().await.unwrap();
        assert_eq!(handle.status(), AgentStatus::Exited);
        let _ = std::fs::remove_dir_all(ws);
    }

    #[tokio::test]
    async fn native_driver_rolls_back_user_message_when_turn_errors() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ws = std::env::temp_dir().join(format!(
            "tylos_native_rollback_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&ws).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        tokio::spawn(async move {
            // Request 1: fail with HTTP 500
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom")
                    .await;
            }
            // Request 2: succeed and record request body
            if let Ok((mut sock, _)) = listener.accept().await {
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
                let body = String::from_utf8_lossy(&buf[hend.unwrap_or(buf.len())..]).into_owned();
                let _ = req_tx.send(body);
                let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"Recovered\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    chunk.len(),
                    chunk
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let profile = AgentProfile {
            id: "tylos-native".to_string(),
            name: "Tylos Native".to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: vec![],
            env: HashMap::new(),
            llm_config: Some(LlmProviderConfig {
                kind: LlmProviderKind::OpenAiCompatible,
                base_url: format!("http://127.0.0.1:{port}"),
                api_key: None,
                model: "mock-model".to_string(),
                temperature: Some(0.0),
                max_tokens: None,
                keep_alive_secs: 30,
            }),
            is_builtin: true,
            available_hint: None,
        };

        let bus = AgentEventBus::new(64);
        let ctx = AgentSessionContext::new("task-rb", "thread-rb", ws.clone(), profile, bus);
        let handle = NativeAgentDriver::new().start_session(ctx).await.unwrap();

        assert!(handle.send_prompt("FIRST_FAILED_PROMPT").await.is_err());
        handle.send_prompt("SECOND_GOOD_PROMPT").await.unwrap();

        let second_body = req_rx.recv().await.unwrap();
        assert!(
            !second_body.contains("FIRST_FAILED_PROMPT"),
            "failed turn must not leave orphan user message in history: {second_body}"
        );
        assert!(second_body.contains("SECOND_GOOD_PROMPT"));

        handle.stop().await.unwrap();
        let _ = std::fs::remove_dir_all(ws);
    }
}
