//! Tier 1 ACP (Agent Client Protocol) driver speaking newline-delimited
//! JSON-RPC 2.0 over stdio to external coding agent adapters.

use crate::driver::{
    AgentDriver, AgentEvent, AgentEventBus, AgentSessionContext, AgentSessionHandle, AgentStatus,
    AgentTier, BoxFuture, ENV_REMOVE_SENTINEL, PermissionDecision, ToolCallStatus,
    format_conversation_history_recap, format_multi_root_workspace_preamble,
};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, oneshot};
use tylos_terminal::{
    ProcessTreeGuard, TerminalSession, TerminalSpawnOptions, TerminalStatus,
    read_persisted_log_from,
};
use tylos_workspace::{PersistedAttachment, attachments_dir, dunce_canonicalize};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ACP_TERM_SEQ: AtomicU64 = AtomicU64::new(1);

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

#[derive(Debug, Clone)]
struct PendingPermissionOption {
    option_id: String,
    kind: String,
}

struct PendingPermission {
    tx: oneshot::Sender<PermissionDecision>,
}

struct ManagedAcpTerminal {
    session: Arc<TerminalSession>,
    log_path: PathBuf,
    output_byte_limit: usize,
}

impl Drop for ManagedAcpTerminal {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.log_path);
    }
}

/// Tier 1 ACP driver launching external stdio JSON-RPC 2.0 agent adapters.
#[derive(Debug, Default, Clone)]
pub struct AcpAgentDriver;

impl AcpAgentDriver {
    pub fn new() -> Self {
        Self
    }
}

impl AgentDriver for AcpAgentDriver {
    fn tier(&self) -> AgentTier {
        AgentTier::Acp
    }

    fn start_session<'a>(
        &'a self,
        ctx: AgentSessionContext,
    ) -> BoxFuture<'a, Result<Arc<dyn AgentSessionHandle>>> {
        Box::pin(async move {
            let handle = AcpSessionHandle::spawn(ctx).await?;
            Ok(handle as Arc<dyn AgentSessionHandle>)
        })
    }
}

/// Live handle to a spawned ACP stdio process and session.
pub struct AcpSessionHandle {
    task_id: String,
    thread_id: String,
    session_id: String,
    available_modes: Vec<String>,
    workspace_root: PathBuf,
    supports_image: bool,
    pending_first_turn_prefix: Arc<Mutex<Option<String>>>,
    event_bus: AgentEventBus,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Arc<Mutex<Option<Child>>>,
    process_job: Arc<Mutex<Option<ProcessTreeGuard>>>,
    next_id: Arc<AtomicU64>,
    pending_requests: Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>,
    pending_permissions: Arc<Mutex<HashMap<String, PendingPermission>>>,
    terminals: Arc<Mutex<HashMap<String, Arc<ManagedAcpTerminal>>>>,
    prompt_lock: Arc<Mutex<()>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    status: Arc<AtomicU8>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
}

impl AcpSessionHandle {
    pub async fn spawn(ctx: AgentSessionContext) -> Result<Arc<Self>> {
        let raw_command = ctx
            .profile
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "ACP profile '{}' has no executable command configured",
                    ctx.profile.id
                )
            })?;

        let (program, args) =
            match crate::resolve_acp_command_with_fallback(raw_command, &ctx.profile.args) {
                Some(resolved) => (resolved.program, resolved.args),
                None => (raw_command.to_string(), ctx.profile.args.clone()),
            };

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(&ctx.workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &ctx.profile.env {
            if v == ENV_REMOVE_SENTINEL {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        for (k, v) in &ctx.env_overrides() {
            if v == ENV_REMOVE_SENTINEL {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP adapter '{program}'"))?;
        let process_job = Arc::new(Mutex::new(
            child.id().and_then(ProcessTreeGuard::for_pid),
        ));

        let child_stdin = child
            .stdin
            .take()
            .context("failed to capture ACP adapter stdin")?;
        let child_stdout = child
            .stdout
            .take()
            .context("failed to capture ACP adapter stdout")?;
        let child_stderr = child.stderr.take();

        let stderr_tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let prompt_lock = Arc::new(Mutex::new(()));

        if let Some(stderr) = child_stderr {
            let tid = ctx.task_id.clone();
            let tail_bg = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        tracing::debug!(task_id = %tid, stderr = %line, "acp adapter stderr");
                        let mut g = tail_bg.lock().await;
                        if g.len() >= 40 {
                            g.remove(0);
                        }
                        g.push(line);
                    }
                }
            });
        }

        let canonical_root = dunce_canonicalize(&ctx.workspace_root);
        let mut allowed_write_roots = vec![canonical_root.clone()];
        for r in &ctx.workspace_roots {
            let cr = dunce_canonicalize(r);
            if !allowed_write_roots.iter().any(|existing| existing == &cr) {
                allowed_write_roots.push(cr);
            }
        }
        let mut allowed_read_roots = allowed_write_roots.clone();
        let att_root = dunce_canonicalize(&attachments_dir());
        if !allowed_read_roots.iter().any(|existing| existing == &att_root) {
            allowed_read_roots.push(att_root);
        }

        let stdin = Arc::new(Mutex::new(Some(child_stdin)));
        let child = Arc::new(Mutex::new(Some(child)));
        let next_id = Arc::new(AtomicU64::new(1));
        let pending_requests: Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_permissions: Arc<Mutex<HashMap<String, PendingPermission>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let terminals: Arc<Mutex<HashMap<String, Arc<ManagedAcpTerminal>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let status = Arc::new(AtomicU8::new(encode_status(AgentStatus::Idle)));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let suppress_updates = Arc::new(AtomicBool::new(false));

        let mut handle = Self {
            task_id: ctx.task_id.clone(),
            thread_id: ctx.thread_id.clone(),
            session_id: String::new(),
            available_modes: Vec::new(),
            workspace_root: ctx.workspace_root.clone(),
            supports_image: false,
            pending_first_turn_prefix: Arc::new(Mutex::new(None)),
            event_bus: ctx.event_bus.clone(),
            stdin: Arc::clone(&stdin),
            child: Arc::clone(&child),
            process_job: Arc::clone(&process_job),
            next_id: Arc::clone(&next_id),
            pending_requests: Arc::clone(&pending_requests),
            pending_permissions: Arc::clone(&pending_permissions),
            terminals: Arc::clone(&terminals),
            prompt_lock: Arc::clone(&prompt_lock),
            stderr_tail: Arc::clone(&stderr_tail),
            status: Arc::clone(&status),
            stopped: Arc::clone(&stopped),
            stop_notify: Arc::clone(&stop_notify),
        };

        // Resolve effective permission policy (global + per-project `.tylos/project.toml`).
        let mut effective_policy = ctx.permission_policy.clone();
        if let Ok(proj_cfg) = tylos_workspace::ProjectConfig::load_for_project(&ctx.workspace_root)
            && let Some(proj_policy) = proj_cfg.permission_policy
        {
            effective_policy = proj_policy;
        }

        // Background NDJSON reader loop handling responses, notifications, and server-initiated requests.
        {
            let task_id = ctx.task_id.clone();
            let thread_id = ctx.thread_id.clone();
            let workspace_root = ctx.workspace_root.clone();
            let canonical_root_bg = canonical_root.clone();
            let allowed_read_roots_bg = allowed_read_roots.clone();
            let allowed_write_roots_bg = allowed_write_roots.clone();
            let permission_policy_bg = effective_policy.clone();
            let event_bus = ctx.event_bus.clone();
            let stdin_bg = Arc::clone(&stdin);
            let child_bg = Arc::clone(&child);
            let process_job_bg = Arc::clone(&process_job);
            let pending_req_bg = Arc::clone(&pending_requests);
            let pending_perm_bg = Arc::clone(&pending_permissions);
            let terminals_bg = Arc::clone(&terminals);
            let status_bg = Arc::clone(&status);
            let stopped_bg = Arc::clone(&stopped);
            let stop_notify_bg = Arc::clone(&stop_notify);
            let suppress_updates_bg = Arc::clone(&suppress_updates);

            tokio::spawn(async move {
                let mut reader = BufReader::new(child_stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        tracing::debug!(task_id = %task_id, line = %trimmed, "ignoring non-JSON line from ACP stdout");
                        continue;
                    };

                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        if let Some(req_id) = msg.get("id").filter(|id| !id.is_null()) {
                            // Server-initiated JSON-RPC request -> handle in its own task so reader stays non-blocking
                            // (essential when `session/request_permission` blocks waiting for user input).
                            let req_id = req_id.clone();
                            let method = method.to_string();
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            let ctx_req = IncomingRequestCtx {
                                task_id: task_id.clone(),
                                thread_id: thread_id.clone(),
                                workspace_root: workspace_root.clone(),
                                canonical_root: canonical_root_bg.clone(),
                                allowed_read_roots: allowed_read_roots_bg.clone(),
                                allowed_write_roots: allowed_write_roots_bg.clone(),
                                permission_policy: permission_policy_bg.clone(),
                                event_bus: event_bus.clone(),
                                stdin: Arc::clone(&stdin_bg),
                                pending_permissions: Arc::clone(&pending_perm_bg),
                                terminals: Arc::clone(&terminals_bg),
                                status: Arc::clone(&status_bg),
                                stop_notify: Arc::clone(&stop_notify_bg),
                            };
                            tokio::spawn(async move {
                                handle_incoming_request(ctx_req, req_id, &method, params).await;
                            });
                        } else if !suppress_updates_bg.load(Ordering::SeqCst) {
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            handle_incoming_notification(
                                &task_id,
                                &thread_id,
                                &event_bus,
                                method,
                                &params,
                            );
                        }
                    } else if let Some(id_val) = msg.get("id").filter(|id| !id.is_null()) {
                        let key = json_id_key(id_val);
                        if let Some(tx) = pending_req_bg.lock().await.remove(&key) {
                            if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                                let code = err_obj
                                    .get("code")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(-32000);
                                let message = err_obj
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("ACP error");
                                let _ = tx.send(Err(anyhow::anyhow!("ACP error ({code}): {message}")));
                            } else {
                                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                let _ = tx.send(Ok(result));
                            }
                        }
                    }
                }

                // EOF on stdout -> unblock any pending requests and transition to Exited/Failed.
                let mut pending = pending_req_bg.lock().await;
                for (_, tx) in pending.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("ACP process closed stdout")));
                }
                drop(pending);

                pending_perm_bg.lock().await.clear();
                terminals_bg.lock().await.clear();

                let exit_code = if let Some(mut ch) = child_bg.lock().await.take() {
                    match tokio::time::timeout(Duration::from_millis(500), ch.wait()).await {
                        Ok(Ok(status)) => status.code(),
                        _ => ch.try_wait().ok().flatten().and_then(|s| s.code()),
                    }
                } else {
                    None
                };
                if let Some(guard) = process_job_bg.lock().await.take() {
                    guard.terminate();
                    drop(guard);
                }

                if !stopped_bg.swap(true, Ordering::SeqCst) {
                    let next_status = match exit_code {
                        Some(0) | None => AgentStatus::Exited,
                        Some(_) => AgentStatus::Failed,
                    };
                    status_bg.store(encode_status(next_status), Ordering::SeqCst);
                    let reason = match exit_code {
                        Some(code) => Some(format!("ACP adapter exited with code {code}")),
                        None => Some("ACP adapter disconnected".to_string()),
                    };
                    event_bus
                        .set_status(&task_id, &thread_id, next_status, reason)
                        .await;
                }
                stop_notify_bg.notify_waiters();
            });
        }

        // Perform ACP initialize -> session/new handshake with 30s RPC timeout.
        let init_res = tokio::time::timeout(
            Duration::from_secs(30),
            send_rpc_request(
                &stdin,
                &next_id,
                &pending_requests,
                &stop_notify,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {
                        "name": "Tylos",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "clientCapabilities": {
                        "fs": {
                            "readTextFile": true,
                            "writeTextFile": true
                        },
                        "terminal": true
                    }
                }),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("ACP initialize timed out after 30s"))
        .and_then(|r| r);
        let init_val = match init_res {
            Ok(v) => v,
            Err(err) => {
                let stderr_msg = stderr_tail.lock().await.join("\n");
                let _ = stop_child_inner(&stdin, &child, &process_job, &stopped, &stop_notify).await;
                if stderr_msg.is_empty() {
                    return Err(err).context("ACP initialize failed");
                }
                return Err(err).context(format!("ACP initialize failed (stderr: {stderr_msg})"));
            }
        };

        let caps = init_val
            .get("agentCapabilities")
            .or_else(|| init_val.get("capabilities"));
        let supports_image = caps
            .and_then(|c| {
                c.get("promptCapabilities")
                    .or_else(|| c.get("prompt_capabilities"))
            })
            .and_then(|p| p.get("image"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let supports_load_session = caps
            .and_then(|c| {
                c.get("loadSession")
                    .or_else(|| c.get("load_session"))
                    .and_then(Value::as_bool)
                    .or_else(|| {
                        c.get("sessionCapabilities")
                            .or_else(|| c.get("session_capabilities"))
                            .and_then(|s| s.get("load"))
                            .map(|v| !v.is_null())
                    })
            })
            .unwrap_or(false);
        let supports_additional_dirs = caps
            .and_then(|c| {
                c.get("sessionCapabilities")
                    .or_else(|| c.get("session_capabilities"))
            })
            .and_then(|s| {
                s.get("additionalDirectories")
                    .or_else(|| s.get("additional_directories"))
            })
            .is_some_and(|v| !v.is_null());

        // Merge global + per-project `.tylos/project.toml` MCP servers (project takes precedence).
        let mut merged_mcp = ctx.mcp_servers.clone();
        if let Ok(proj_cfg) = tylos_workspace::ProjectConfig::load_for_project(&ctx.workspace_root) {
            for srv in proj_cfg.mcp_servers {
                if let Some(existing) = merged_mcp.iter_mut().find(|e| e.name == srv.name) {
                    *existing = srv;
                } else {
                    merged_mcp.push(srv);
                }
            }
        }
        let mcp_servers: Vec<Value> = merged_mcp
            .iter()
            .filter(|m| m.enabled)
            .map(mcp_config_to_acp_value)
            .collect();

        let additional_dirs: Vec<String> = allowed_write_roots
            .iter()
            .filter(|r| *r != &canonical_root)
            .map(|r| r.to_string_lossy().into_owned())
            .collect();

        // Attempt native ACP `session/load` when resuming a persisted conversation after restart.
        // Suppress `session/update` notifications while `session/load` executes so adapters like
        // `agy acp` that replay prior turns over `session/update` do not duplicate old history
        // after the user's new prompt.
        let mut resumed_native = false;
        let mut session_id = String::new();
        let mut available_modes: Vec<String> = Vec::new();
        if supports_load_session
            && let Some(prev_sid) = ctx
                .resume_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let mut load_params = json!({
                "sessionId": prev_sid,
                "cwd": ctx.workspace_root.to_string_lossy(),
                "mcpServers": mcp_servers,
            });
            if supports_additional_dirs && !additional_dirs.is_empty() {
                load_params["additionalDirectories"] = json!(additional_dirs);
            }
            suppress_updates.store(true, Ordering::SeqCst);
            let load_res = tokio::time::timeout(
                Duration::from_secs(12),
                send_rpc_request(
                    &stdin,
                    &next_id,
                    &pending_requests,
                    &stop_notify,
                    "session/load",
                    load_params,
                ),
            )
            .await;
            suppress_updates.store(false, Ordering::SeqCst);
            match load_res {
                Ok(Ok(val)) => {
                    resumed_native = true;
                    session_id = prev_sid.to_string();
                    available_modes = extract_available_mode_ids(&val);
                }
                Ok(Err(err)) => {
                    tracing::debug!(
                        task_id = %ctx.task_id,
                        session_id = %prev_sid,
                        "ACP session/load failed; falling back to session/new: {err}"
                    );
                }
                Err(_) => {
                    tracing::debug!(
                        task_id = %ctx.task_id,
                        session_id = %prev_sid,
                        "ACP session/load timed out; falling back to session/new"
                    );
                }
            }
        }

        if session_id.is_empty() {
            let mut new_params = json!({
                "cwd": ctx.workspace_root.to_string_lossy(),
                "mcpServers": mcp_servers,
            });
            let sent_with_extra_dirs = supports_additional_dirs && !additional_dirs.is_empty();
            if sent_with_extra_dirs {
                new_params["additionalDirectories"] = json!(additional_dirs);
            }
            let mut session_res = tokio::time::timeout(
                Duration::from_secs(30),
                send_rpc_request(
                    &stdin,
                    &next_id,
                    &pending_requests,
                    &stop_notify,
                    "session/new",
                    new_params,
                ),
            )
            .await
            .map_err(|_| anyhow::anyhow!("ACP session/new timed out after 30s"))
            .and_then(|r| r);

            // Graceful fallback if an adapter advertises additionalDirectories but rejects the param shape.
            if session_res.is_err() && sent_with_extra_dirs {
                session_res = tokio::time::timeout(
                    Duration::from_secs(30),
                    send_rpc_request(
                        &stdin,
                        &next_id,
                        &pending_requests,
                        &stop_notify,
                        "session/new",
                        json!({
                            "cwd": ctx.workspace_root.to_string_lossy(),
                            "mcpServers": mcp_servers,
                        }),
                    ),
                )
                .await
                .map_err(|_| anyhow::anyhow!("ACP session/new timed out after 30s"))
                .and_then(|r| r);
            }

            let session_val = match session_res {
                Ok(v) => v,
                Err(err) => {
                    let _ =
                        stop_child_inner(&stdin, &child, &process_job, &stopped, &stop_notify).await;
                    return Err(err).context("ACP session/new failed");
                }
            };

            available_modes = extract_available_mode_ids(&session_val);
            session_id = session_val
                .get("sessionId")
                .or_else(|| session_val.get("session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("default-session")
                .to_string();
        }

        // Compose optional one-time context prefix for multi-root workspaces and fallback history resume.
        let mut prefix_parts: Vec<String> = Vec::new();
        if !resumed_native {
            if let Some(ws_preamble) =
                format_multi_root_workspace_preamble(ctx.workspace_name.as_deref(), &ctx.workspace_roots)
            {
                prefix_parts.push(ws_preamble);
            }
            // Inject Tylos rules, persistent memories (.tylos/MEMORY.md, ~/.tylos/MEMORY.md),
            // and discovered skills catalog so ACP agents share the exact same project context as Native AI.
            let eff_rules = tylos_workspace::load_effective_rules(
                &ctx.workspace_root,
                ctx.active_file.as_deref(),
                true,
            );
            if !eff_rules.is_empty() {
                let mut rules_txt = eff_rules.combined_system_prompt;
                if rules_txt.len() > 20_000 {
                    let mut cut = 20_000;
                    while cut > 0 && !rules_txt.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    rules_txt.truncate(cut);
                    rules_txt.push_str("\n...[truncated]");
                }
                prefix_parts.push(format!("<workspace_rules_and_memory>\n{rules_txt}\n</workspace_rules_and_memory>"));
            }
            let discovered_skills = tylos_workspace::discover_skills(&ctx.workspace_root);
            let skills_txt = tylos_workspace::format_skills_catalog_prompt(&discovered_skills);
            if !skills_txt.is_empty() {
                prefix_parts.push(format!("<workspace_skills>\n{skills_txt}\n</workspace_skills>"));
            }
            if let Some(recap) = format_conversation_history_recap(&ctx.initial_history, 28_000) {
                prefix_parts.push(recap);
            }
        }
        let initial_prefix = if prefix_parts.is_empty() {
            None
        } else {
            Some(prefix_parts.join("\n\n"))
        };

        handle.session_id = session_id;
        handle.available_modes = available_modes;
        handle.supports_image = supports_image;
        *handle.pending_first_turn_prefix.lock().await = initial_prefix;

        // Apply user-selected model override on startup if requested (e.g. Gemini 4 Neon / Claude Opus).
        if let Some(ref model_id) = ctx
            .model_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match tokio::time::timeout(Duration::from_secs(10), handle.set_model(model_id)).await {
                Ok(Ok(_)) => {
                    tracing::info!(
                        task_id = %handle.task_id,
                        model = %model_id,
                        "applied ACP session/set_model override"
                    );
                }
                Ok(Err(err)) => {
                    tracing::debug!(
                        task_id = %handle.task_id,
                        model = %model_id,
                        "ACP session/set_model rejected override: {err}"
                    );
                }
                Err(_) => {
                    tracing::debug!(
                        task_id = %handle.task_id,
                        model = %model_id,
                        "ACP session/set_model timed out"
                    );
                }
            }
        }

        // Note: intentionally do NOT broadcast `AgentStatus::Idle` here because callers immediately
        // follow `spawn` with `send_prompt_with_attachments`; broadcasting `Idle` prematurely clears
        // the chat spinner / lets double-submits race before the first turn even begins.
        tracing::debug!(
            task_id = %handle.task_id,
            session_id = %handle.session_id,
            resumed_native,
            "ACP session ready"
        );

        Ok(Arc::new(handle))
    }

    pub fn acp_session_id(&self) -> &str {
        &self.session_id
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub async fn set_mode(&self, mode_id: &str) -> Result<Value> {
        let Some(effective_mode) = resolve_acp_mode_id(mode_id, &self.available_modes) else {
            return Ok(Value::Null);
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            send_rpc_request(
                &self.stdin,
                &self.next_id,
                &self.pending_requests,
                &self.stop_notify,
                "session/set_mode",
                json!({ "sessionId": self.session_id, "modeId": effective_mode }),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("ACP session/set_mode timed out after 5s"))?
    }

    pub async fn set_model(&self, model_id: &str) -> Result<Value> {
        send_rpc_request(
            &self.stdin,
            &self.next_id,
            &self.pending_requests,
            &self.stop_notify,
            "session/set_model",
            json!({ "sessionId": self.session_id, "modelId": model_id }),
        )
        .await
    }

    pub async fn recent_stderr(&self) -> String {
        self.stderr_tail.lock().await.join("\n")
    }

    async fn set_status(&self, next: AgentStatus, reason: Option<String>) {
        self.status.store(encode_status(next), Ordering::SeqCst);
        self.event_bus
            .set_status(&self.task_id, &self.thread_id, next, reason)
            .await;
    }
}

impl AgentSessionContext {
    fn env_overrides(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

impl AgentSessionHandle for AcpSessionHandle {
    fn task_id(&self) -> &str {
        &self.task_id
    }

    fn thread_id(&self) -> &str {
        &self.thread_id
    }

    fn tier(&self) -> AgentTier {
        AgentTier::Acp
    }

    fn send_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<()>> {
        self.send_prompt_with_attachments(prompt, &[])
    }

    fn send_prompt_with_attachments<'a>(
        &'a self,
        prompt: &'a str,
        attachments: &'a [PersistedAttachment],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let _turn_guard = self.prompt_lock.lock().await;
            if self.stopped.load(Ordering::SeqCst) {
                bail!("ACP session is already stopped");
            }
            self.set_status(AgentStatus::Working, Some("Thinking...".to_string()))
                .await;

            let prefix = self.pending_first_turn_prefix.lock().await.take();
            let mut effective_text = match prefix {
                Some(p) if !p.is_empty() => format!("{p}\n\n{prompt}"),
                _ => prompt.to_string(),
            };

            let mut blocks: Vec<Value> = Vec::new();
            let mut fallback_refs: Vec<String> = Vec::new();
            const MAX_IMAGE_BYTES: u64 = 15 * 1024 * 1024;
            for att in attachments {
                let is_img = att.mime_type.starts_with("image/");
                if self.supports_image
                    && is_img
                    && let Ok(meta) = fs::metadata(&att.path)
                    && meta.len() <= MAX_IMAGE_BYTES
                    && let Ok(raw) = fs::read(&att.path)
                {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
                    blocks.push(json!({
                        "type": "image",
                        "data": b64,
                        "mimeType": att.mime_type,
                    }));
                } else {
                    fallback_refs.push(format!("- {} ({})", att.label, att.path.display()));
                }
            }
            if !fallback_refs.is_empty() {
                if !effective_text.is_empty() {
                    effective_text.push_str("\n\n");
                }
                effective_text.push_str("Attached file(s):\n");
                effective_text.push_str(&fallback_refs.join("\n"));
            }
            if !effective_text.trim().is_empty() || blocks.is_empty() {
                blocks.push(json!({ "type": "text", "text": effective_text }));
            }

            let res = send_rpc_request(
                &self.stdin,
                &self.next_id,
                &self.pending_requests,
                &self.stop_notify,
                "session/prompt",
                json!({
                    "sessionId": self.session_id,
                    "prompt": blocks,
                }),
            )
            .await;

            match res {
                Ok(val) => {
                    if let Some(usage) = val
                        .get("usage")
                        .or_else(|| val.pointer("/_meta/antigravity/turnUsage"))
                    {
                        emit_usage_from_value(&self.task_id, &self.thread_id, &self.event_bus, usage);
                    }
                    let stop_reason = val
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .map(|s| format!("stopReason={s}"));
                    self.event_bus.emit(AgentEvent::TurnCompleted {
                        task_id: self.task_id.clone(),
                        thread_id: self.thread_id.clone(),
                        summary: stop_reason,
                    });
                    if !self.stopped.load(Ordering::SeqCst) {
                        self.set_status(AgentStatus::Idle, Some("turn completed".to_string()))
                            .await;
                        let hook_root = self.workspace_root.clone();
                        let hook_payload = json!({
                            "event": "post_turn",
                            "task_id": self.task_id,
                            "thread_id": self.thread_id,
                            "tier": "acp",
                        });
                        tokio::task::spawn_blocking(move || {
                            let _ = tylos_workspace::run_lifecycle_hooks(
                                &hook_root,
                                tylos_workspace::HookEventKind::PostTurn,
                                None,
                                &hook_payload,
                            );
                        });
                    }
                    Ok(())
                }
                Err(err) => {
                    self.event_bus.emit(AgentEvent::Error {
                        task_id: self.task_id.clone(),
                        thread_id: self.thread_id.clone(),
                        message: err.to_string(),
                    });
                    if !self.stopped.load(Ordering::SeqCst) {
                        self.set_status(AgentStatus::Failed, Some(err.to_string()))
                            .await;
                    }
                    Err(err)
                }
            }
        })
    }

    fn external_session_id(&self) -> Option<String> {
        if self.session_id.is_empty() {
            None
        } else {
            Some(self.session_id.clone())
        }
    }

    fn set_model<'a>(&'a self, model_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            AcpSessionHandle::set_model(self, model_id).await?;
            Ok(())
        })
    }

    fn set_mode<'a>(&'a self, mode_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            AcpSessionHandle::set_mode(self, mode_id).await?;
            Ok(())
        })
    }

    fn respond_permission<'a>(
        &'a self,
        request_id: &'a str,
        decision: PermissionDecision,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let pending = self
                .pending_permissions
                .lock()
                .await
                .remove(request_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("no pending ACP permission request with id '{request_id}'")
                })?;
            let _ = pending.tx.send(decision);
            Ok(())
        })
    }

    fn send_raw_pty<'a>(&'a self, _bytes: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { bail!("raw PTY input is not supported on Tier 1 ACP sessions") })
    }

    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            send_rpc_notification(
                &self.stdin,
                "session/cancel",
                json!({ "sessionId": self.session_id }),
            )
            .await?;

            // Reject any open permission prompts so waiting tasks unblock cleanly.
            let mut perms = self.pending_permissions.lock().await;
            for (_, perm) in perms.drain() {
                let _ = perm.tx.send(PermissionDecision::Reject);
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let was_stopped = stop_child_inner(
                &self.stdin,
                &self.child,
                &self.process_job,
                &self.stopped,
                &self.stop_notify,
            )
            .await?;
            self.terminals.lock().await.clear();
            let mut perms = self.pending_permissions.lock().await;
            for (_, perm) in perms.drain() {
                let _ = perm.tx.send(PermissionDecision::Reject);
            }
            drop(perms);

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

async fn stop_child_inner(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    child: &Arc<Mutex<Option<Child>>>,
    process_job: &Arc<Mutex<Option<ProcessTreeGuard>>>,
    stopped: &Arc<AtomicBool>,
    stop_notify: &Arc<Notify>,
) -> Result<bool> {
    let was_stopped = stopped.swap(true, Ordering::SeqCst);
    *stdin.lock().await = None;
    if let Some(guard) = process_job.lock().await.take() {
        guard.terminate();
        drop(guard);
    }
    if let Some(mut ch) = child.lock().await.take() {
        let _ = ch.kill().await;
        let _ = tokio::time::timeout(Duration::from_millis(500), ch.wait()).await;
    }
    stop_notify.notify_waiters();
    Ok(was_stopped)
}

fn extract_available_mode_ids(session_val: &Value) -> Vec<String> {
    session_val
        .get("modes")
        .and_then(|m| {
            m.get("availableModes")
                .or_else(|| m.get("available_modes"))
                .and_then(Value::as_array)
        })
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.get("id")
                        .or_else(|| item.get("modeId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Maps Tylos's logical composer mode (`agent`, `plan`, `ask`) to a mode ID actually
/// supported by the ACP server's `availableModes`. Returns `None` when the RPC should
/// be skipped (e.g., `agy acp` rejects unknown `"agent"`/`"ask"` mode IDs and defaults
/// to normal execution mode unless `"plan"` is requested).
fn resolve_acp_mode_id(requested: &str, available_modes: &[String]) -> Option<String> {
    let req = requested.trim();
    if req.is_empty() {
        return None;
    }
    if available_modes.is_empty() {
        // Adapter didn't advertise available modes: skip no-op default `"agent"` RPC so
        // adapters that don't implement `session/set_mode` never error/stall on startup.
        return if req.eq_ignore_ascii_case("agent") {
            None
        } else {
            Some(req.to_string())
        };
    }
    if let Some(exact) = available_modes.iter().find(|m| m.eq_ignore_ascii_case(req)) {
        return Some(exact.clone());
    }
    match req.to_ascii_lowercase().as_str() {
        // Default coding mode: avoid overriding adapter's default unless an explicit alias exists.
        "agent" => None,
        // Read-only Q&A mode: only send if server advertises a matching read-only mode; otherwise
        // rely on Tylos's `[ASK MODE]` prompt wrapper.
        "ask" => available_modes
            .iter()
            .find(|m| m.eq_ignore_ascii_case("ask") || m.eq_ignore_ascii_case("read-only"))
            .cloned(),
        _ => None,
    }
}

fn json_id_key(id: &Value) -> String {
    match id {
        Value::Number(n) => format!("n:{n}"),
        Value::String(s) => format!("s:{s}"),
        other => other.to_string(),
    }
}

async fn write_ndjson(stdin: &Arc<Mutex<Option<ChildStdin>>>, payload: &Value) -> Result<()> {
    let mut line = serde_json::to_string(payload)?;
    line.push('\n');
    let mut guard = stdin.lock().await;
    let writer = guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("ACP stdin pipe is closed"))?;
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn send_rpc_request(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    next_id: &Arc<AtomicU64>,
    pending: &Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>,
    stop_notify: &Arc<Notify>,
    method: &str,
    params: Value,
) -> Result<Value> {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let key = format!("n:{id}");
    let (tx, rx) = oneshot::channel();
    pending.lock().await.insert(key.clone(), tx);

    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });

    if let Err(err) = write_ndjson(stdin, &msg).await {
        pending.lock().await.remove(&key);
        return Err(err);
    }

    tokio::select! {
        biased;
        _ = stop_notify.notified() => {
            pending.lock().await.remove(&key);
            bail!("ACP session stopped while waiting for '{method}'");
        }
        res = rx => {
            res.map_err(|_| anyhow::anyhow!("ACP response channel dropped for '{method}'"))?
        }
    }
}

async fn send_rpc_notification(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    method: &str,
    params: Value,
) -> Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    write_ndjson(stdin, &msg).await
}

async fn send_rpc_response(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    id: Value,
    result: Value,
) -> Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    write_ndjson(stdin, &msg).await
}

async fn send_rpc_error(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    id: Value,
    code: i64,
    message: &str,
) -> Result<()> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    });
    write_ndjson(stdin, &msg).await
}

fn mcp_config_to_acp_value(cfg: &tylos_workspace::McpServerConfig) -> Value {
    use crate::mcp::interpolate_env_vars;
    match cfg.transport {
        tylos_workspace::McpTransportKind::Stdio => {
            let env_arr: Vec<Value> = cfg
                .env
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": interpolate_env_vars(v) }))
                .collect();
            let args: Vec<String> = cfg.args.iter().map(|a| interpolate_env_vars(a)).collect();
            json!({
                "name": cfg.name,
                "command": interpolate_env_vars(cfg.command.as_deref().unwrap_or("")),
                "args": args,
                "env": env_arr,
            })
        }
        tylos_workspace::McpTransportKind::Http => {
            let headers_arr: Vec<Value> = cfg
                .headers
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": interpolate_env_vars(v) }))
                .collect();
            json!({
                "type": "http",
                "name": cfg.name,
                "url": interpolate_env_vars(cfg.url.as_deref().unwrap_or("")),
                "headers": headers_arr,
            })
        }
    }
}

struct IncomingRequestCtx {
    task_id: String,
    thread_id: String,
    workspace_root: PathBuf,
    canonical_root: PathBuf,
    allowed_read_roots: Vec<PathBuf>,
    allowed_write_roots: Vec<PathBuf>,
    permission_policy: tylos_workspace::PermissionPolicyConfig,
    event_bus: AgentEventBus,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending_permissions: Arc<Mutex<HashMap<String, PendingPermission>>>,
    terminals: Arc<Mutex<HashMap<String, Arc<ManagedAcpTerminal>>>>,
    status: Arc<AtomicU8>,
    stop_notify: Arc<Notify>,
}

fn emit_usage_from_value(
    task_id: &str,
    thread_id: &str,
    event_bus: &AgentEventBus,
    usage: &Value,
) {
    let input = usage
        .get("inputTokens")
        .or_else(|| usage.get("input_tokens"))
        .or_else(|| usage.get("promptTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("cachedInputTokens")
        .or_else(|| usage.get("cached_input_tokens"))
        .or_else(|| usage.get("cacheReadInputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("outputTokens")
        .or_else(|| usage.get("output_tokens"))
        .or_else(|| usage.get("completionTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = usage
        .get("reasoningTokens")
        .or_else(|| usage.get("reasoning_tokens"))
        .or_else(|| usage.get("thoughtTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cost_micros = usage
        .get("estimatedCostMicrosUsd")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if input > 0 || output > 0 || cached > 0 || reasoning > 0 {
        event_bus.emit(AgentEvent::UsageUpdated {
            task_id: task_id.to_string(),
            thread_id: thread_id.to_string(),
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
            reasoning_tokens: reasoning,
            estimated_cost_micros_usd: cost_micros,
        });
    }
}

fn extract_content_text(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(s) = val.get("text").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                out.push_str(t);
            } else if let Some(inner) = item.get("content") {
                out.push_str(&extract_content_text(inner));
            }
        }
        return out;
    }
    if let Some(inner) = val.get("content") {
        return extract_content_text(inner);
    }
    String::new()
}

fn parse_tool_status(raw: Option<&str>) -> ToolCallStatus {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("pending") => ToolCallStatus::Pending,
        Some("in_progress") | Some("running") => ToolCallStatus::Running,
        Some("completed") | Some("done") | Some("success") => ToolCallStatus::Completed,
        Some("failed") | Some("error") | Some("cancelled") => ToolCallStatus::Failed,
        _ => ToolCallStatus::Running,
    }
}

fn handle_incoming_notification(
    task_id: &str,
    thread_id: &str,
    event_bus: &AgentEventBus,
    method: &str,
    params: &Value,
) {
    if method != "session/update" {
        return;
    }

    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "agent_thought_chunk" | "thought" | "thinking" | "reasoning" => {
            let delta = update
                .get("content")
                .or_else(|| update.get("text"))
                .map(extract_content_text)
                .unwrap_or_default();
            if !delta.is_empty() {
                event_bus.emit(AgentEvent::ThinkingDelta {
                    task_id: task_id.to_string(),
                    thread_id: thread_id.to_string(),
                    delta,
                });
            }
        }
        "agent_message_chunk" | "message_chunk" => {
            let delta = update
                .get("content")
                .or_else(|| update.get("text"))
                .map(extract_content_text)
                .unwrap_or_default();
            if !delta.is_empty() {
                event_bus.emit(AgentEvent::MarkdownDelta {
                    task_id: task_id.to_string(),
                    thread_id: thread_id.to_string(),
                    delta,
                });
            }
        }
        "usage_update" | "turn_usage" => {
            emit_usage_from_value(task_id, thread_id, event_bus, update);
        }
        "plan" => {
            if let Some(entries) = update.get("entries").and_then(Value::as_array) {
                let steps: Vec<tylos_workspace::PlanStep> = entries
                    .iter()
                    .enumerate()
                    .filter_map(|(ix, e)| {
                        let content = e.get("content").and_then(Value::as_str)?.trim();
                        if content.is_empty() {
                            return None;
                        }
                        let status = match e
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "in_progress" => tylos_workspace::PlanStepStatus::InProgress,
                            "completed" | "done" => tylos_workspace::PlanStepStatus::Done,
                            "failed" => tylos_workspace::PlanStepStatus::Failed,
                            "skipped" => tylos_workspace::PlanStepStatus::Skipped,
                            _ => tylos_workspace::PlanStepStatus::Pending,
                        };
                        Some(tylos_workspace::PlanStep {
                            id: format!("acp-step-{}", ix + 1),
                            title: content.to_string(),
                            status,
                        })
                    })
                    .collect();
                if !steps.is_empty() {
                    event_bus.emit(AgentEvent::PlanUpdated {
                        task_id: task_id.to_string(),
                        thread_id: thread_id.to_string(),
                        steps,
                    });
                }
            }
        }
        "current_mode_update" => {
            if let Some(mode) = update.get("currentModeId").and_then(Value::as_str) {
                tracing::debug!(task_id = %task_id, mode = %mode, "ACP mode updated");
            }
        }
        "tool_call" | "tool_call_update" => {
            let tool_call_id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let arguments_json = update
                .get("rawInput")
                .or_else(|| update.get("arguments"))
                .map(|v| {
                    if let Some(s) = v.as_str() {
                        s.to_string()
                    } else {
                        v.to_string()
                    }
                })
                .unwrap_or_else(|| "{}".to_string());
            let status = if kind == "tool_call" && update.get("status").is_none() {
                ToolCallStatus::Running
            } else {
                parse_tool_status(update.get("status").and_then(Value::as_str))
            };
            let output = update
                .get("rawOutput")
                .map(|v| {
                    if let Some(s) = v.as_str() {
                        s.to_string()
                    } else {
                        v.to_string()
                    }
                })
                .or_else(|| {
                    update
                        .get("content")
                        .map(extract_content_text)
                        .filter(|s| !s.is_empty())
                });

            event_bus.emit(AgentEvent::ToolCallUpdate {
                task_id: task_id.to_string(),
                thread_id: thread_id.to_string(),
                tool_call_id,
                name,
                arguments_json,
                status,
                output,
            });
        }
        _ => {}
    }
}

async fn handle_incoming_request(
    ctx: IncomingRequestCtx,
    req_id: Value,
    method: &str,
    params: Value,
) {
    let result = match method {
        "session/request_permission" => handle_permission_request(&ctx, &req_id, &params).await,
        "fs/read_text_file" => handle_fs_read(&ctx, &params).await,
        "fs/write_text_file" => handle_fs_write(&ctx, &params).await,
        "terminal/create" => handle_terminal_create(&ctx, &params).await,
        "terminal/output" => handle_terminal_output(&ctx, &params).await,
        "terminal/wait_for_exit" => handle_terminal_wait(&ctx, &params).await,
        "terminal/kill" => handle_terminal_kill(&ctx, &params).await,
        "terminal/release" => handle_terminal_release(&ctx, &params).await,
        other => Err(anyhow::anyhow!("unsupported ACP client method '{other}'")),
    };

    match result {
        Ok(val) => {
            let _ = send_rpc_response(&ctx.stdin, req_id, val).await;
        }
        Err(err) => {
            let _ = send_rpc_error(&ctx.stdin, req_id, -32001, &err.to_string()).await;
        }
    }
}

async fn handle_permission_request(
    ctx: &IncomingRequestCtx,
    req_id: &Value,
    params: &Value,
) -> Result<Value> {
    let request_id = format!("acp-perm-{}", json_id_key(req_id));
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let tool_name = tool_call
        .get("title")
        .or_else(|| tool_call.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("tool_call")
        .to_string();
    let description = tool_call
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Permission requested by agent")
        .to_string();
    let arguments_json = tool_call
        .get("rawInput")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".to_string());

    let options: Vec<PendingPermissionOption> = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt
                        .get("optionId")
                        .and_then(Value::as_str)?
                        .to_string();
                    let kind = opt
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("allow_once")
                        .to_string();
                    Some(PendingPermissionOption { option_id, kind })
                })
                .collect()
        })
        .unwrap_or_default();

    let pick_option = |preferred_kinds: &[&str]| -> Option<String> {
        for pref in preferred_kinds {
            if let Some(found) = options.iter().find(|o| o.kind.eq_ignore_ascii_case(pref)) {
                return Some(found.option_id.clone());
            }
        }
        None
    };

    // Lifecycle Hook: `PreToolUse` (blocking hook returning exit code 2 denies tool execution).
    {
        let hook_root = ctx.workspace_root.clone();
        let tname_bg = tool_name.clone();
        let payload_bg = json!({
            "event": "pre_tool_use",
            "tier": "acp",
            "tool_name": tool_name,
            "arguments_json": arguments_json,
        });
        let hook_res = tokio::task::spawn_blocking(move || {
            tylos_workspace::run_lifecycle_hooks(
                &hook_root,
                tylos_workspace::HookEventKind::PreToolUse,
                Some(&tname_bg),
                &payload_bg,
            )
        })
        .await
        .unwrap_or_default();
        if hook_res.iter().any(|r| r.blocked) {
            let outcome = match pick_option(&["reject_once", "reject_always"]) {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            };
            return Ok(json!({ "outcome": outcome }));
        }
    }

    // Evaluate configured PermissionPolicyConfig (AlwaysProceed / RequestReview / Strict +
    // built-in dangerous command & protected-file denylists) before prompting the user.
    let tool_kind = tool_call
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let policy_tool_name = if tool_kind.contains("execute")
        || tool_kind.contains("bash")
        || tool_kind.contains("shell")
        || tool_kind.contains("terminal")
        || tool_name.to_ascii_lowercase().contains("command")
    {
        "run_command"
    } else if tool_kind.contains("edit")
        || tool_kind.contains("write")
        || tool_kind.contains("delete")
    {
        "write_file"
    } else {
        tool_name.as_str()
    };
    let decision = match tylos_ai::sandbox::evaluate_tool_policy(
        policy_tool_name,
        &arguments_json,
        true,
        &ctx.permission_policy,
    ) {
        tylos_ai::sandbox::ToolPolicyDecision::Allow => PermissionDecision::ApproveOnce,
        tylos_ai::sandbox::ToolPolicyDecision::Deny(reason) => {
            tracing::warn!(
                task_id = %ctx.task_id,
                tool = %tool_name,
                reason = %reason,
                "ACP permission request hard-denied by security policy"
            );
            PermissionDecision::Reject
        }
        tylos_ai::sandbox::ToolPolicyDecision::Ask(_) => {
            let (tx, rx) = oneshot::channel();
            ctx.pending_permissions.lock().await.insert(
                request_id.clone(),
                PendingPermission { tx },
            );

            ctx.status
                .store(encode_status(AgentStatus::WaitingForInput), Ordering::SeqCst);
            ctx.event_bus
                .set_status(
                    &ctx.task_id,
                    &ctx.thread_id,
                    AgentStatus::WaitingForInput,
                    Some(format!("approval required for {tool_name}")),
                )
                .await;

            ctx.event_bus.emit(AgentEvent::PermissionRequired {
                task_id: ctx.task_id.clone(),
                thread_id: ctx.thread_id.clone(),
                request_id: request_id.clone(),
                tool_name,
                description,
                arguments_json,
            });

            let user_decision = tokio::select! {
                biased;
                _ = ctx.stop_notify.notified() => {
                    ctx.pending_permissions.lock().await.remove(&request_id);
                    PermissionDecision::Reject
                }
                res = rx => {
                    res.unwrap_or(PermissionDecision::Reject)
                }
            };

            if decode_status(ctx.status.load(Ordering::SeqCst)) == AgentStatus::WaitingForInput {
                ctx.status
                    .store(encode_status(AgentStatus::Working), Ordering::SeqCst);
                ctx.event_bus
                    .set_status(
                        &ctx.task_id,
                        &ctx.thread_id,
                        AgentStatus::Working,
                        Some("permission resolved".to_string()),
                    )
                    .await;
            }
            user_decision
        }
    };

    let outcome = match decision {
        PermissionDecision::ApproveOnce => {
            let opt_id = pick_option(&["allow_once", "allow_always"])
                .or_else(|| options.first().map(|o| o.option_id.clone()))
                .unwrap_or_else(|| "allow_once".to_string());
            json!({ "outcome": { "outcome": "selected", "optionId": opt_id } })
        }
        PermissionDecision::ApproveAlways => {
            let opt_id = pick_option(&["allow_always", "allow_once"])
                .or_else(|| options.first().map(|o| o.option_id.clone()))
                .unwrap_or_else(|| "allow_always".to_string());
            json!({ "outcome": { "outcome": "selected", "optionId": opt_id } })
        }
        PermissionDecision::Reject => {
            if let Some(opt_id) = pick_option(&["reject_once", "reject_always"]) {
                json!({ "outcome": { "outcome": "selected", "optionId": opt_id } })
            } else {
                json!({ "outcome": { "outcome": "cancelled" } })
            }
        }
    };

    Ok(outcome)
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

fn path_within_any_root(resolved: &Path, allowed_roots: &[PathBuf]) -> bool {
    allowed_roots.iter().any(|root| resolved.starts_with(root))
}

fn resolve_confined_workspace_path(
    workspace_root: &Path,
    canonical_root: &Path,
    allowed_roots: &[PathBuf],
    raw_path: &str,
    must_exist: bool,
) -> Result<PathBuf> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        bail!("path must not be empty");
    }
    let input = Path::new(trimmed);
    let candidate = if input.is_absolute() {
        let mut out = PathBuf::new();
        for comp in input.components() {
            match comp {
                Component::Prefix(p) => out.push(p.as_os_str()),
                Component::RootDir => out.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::Normal(seg) => out.push(seg),
                Component::ParentDir => {
                    if !out.pop() {
                        bail!("invalid parent traversal in path '{raw_path}'");
                    }
                }
            }
        }
        out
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
                            workspace_root.display()
                        );
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    bail!("invalid path component in '{raw_path}'");
                }
            }
        }
        let mut joined = canonical_root.to_path_buf();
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
        if !path_within_any_root(&resolved, allowed_roots) {
            bail!(
                "resolved path '{}' escapes allowed workspace roots (primary '{}')",
                resolved.display(),
                canonical_root.display()
            );
        }
        return Ok(resolved);
    }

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
        ancestor = ancestor
            .parent()
            .ok_or_else(|| anyhow::anyhow!("path '{}' has no valid parent", candidate.display()))?;
    }
    let ancestor_meta = fs::symlink_metadata(ancestor)
        .with_context(|| format!("failed to inspect ancestor '{}'", ancestor.display()))?;
    if ancestor_meta.file_type().is_symlink() && fs::canonicalize(ancestor).is_err() {
        bail!(
            "path '{}' traverses a dangling symlink '{}'",
            candidate.display(),
            ancestor.display()
        );
    }
    let resolved_ancestor = strict_canonicalize(ancestor)?;
    if !path_within_any_root(&resolved_ancestor, allowed_roots) {
        bail!(
            "path '{}' escapes allowed workspace roots (primary '{}')",
            candidate.display(),
            canonical_root.display()
        );
    }
    let mut out = resolved_ancestor;
    for seg in tail.into_iter().rev() {
        out.push(seg);
    }
    Ok(out)
}

async fn handle_fs_read(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    let raw_path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'path' in fs/read_text_file"))?;
    let resolved = resolve_confined_workspace_path(
        &ctx.workspace_root,
        &ctx.canonical_root,
        &ctx.allowed_read_roots,
        raw_path,
        true,
    )?;
    let raw = fs::read_to_string(&resolved)
        .with_context(|| format!("failed to read {}", resolved.display()))?;

    let start_line = params
        .get("line")
        .and_then(Value::as_u64)
        .map(|l| l.max(1) as usize);
    let limit = params.get("limit").and_then(Value::as_u64).map(|l| l as usize);

    let content = if start_line.is_some() || limit.is_some() {
        let lines: Vec<&str> = raw.lines().collect();
        let start_idx = start_line.unwrap_or(1).saturating_sub(1).min(lines.len());
        let end_idx = match limit {
            Some(lim) => start_idx.saturating_add(lim).min(lines.len()),
            None => lines.len(),
        };
        lines[start_idx..end_idx].join("\n")
    } else {
        raw
    };

    Ok(json!({ "content": content }))
}

async fn handle_fs_write(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    let raw_path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'path' in fs/write_text_file"))?;
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'content' in fs/write_text_file"))?;
    let resolved = resolve_confined_workspace_path(
        &ctx.workspace_root,
        &ctx.canonical_root,
        &ctx.allowed_write_roots,
        raw_path,
        false,
    )?;
    if tylos_ai::sandbox::is_protected_write_path(&resolved.to_string_lossy()) {
        bail!(
            "write blocked by security policy: '{}' is a protected file (.git/hooks, .git/config, or .env secret)",
            resolved.display()
        );
    }
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&resolved, content)
        .with_context(|| format!("failed to write {}", resolved.display()))?;
    Ok(json!({}))
}

async fn handle_terminal_create(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    let raw_cmd = params
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'command' in terminal/create"))?;
    let args: Vec<String> = params
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let cwd = if let Some(cwd_str) = params.get("cwd").and_then(Value::as_str) {
        resolve_confined_workspace_path(
            &ctx.workspace_root,
            &ctx.canonical_root,
            &ctx.allowed_write_roots,
            cwd_str,
            true,
        )?
    } else {
        ctx.workspace_root.clone()
    };
    let mut env_pairs = Vec::new();
    if let Some(env_arr) = params.get("env").and_then(Value::as_array) {
        for item in env_arr {
            if let (Some(k), Some(v)) = (
                item.get("name").and_then(Value::as_str),
                item.get("value").and_then(Value::as_str),
            ) {
                env_pairs.push((k.to_string(), v.to_string()));
            }
        }
    }
    let output_byte_limit = params
        .get("outputByteLimit")
        .and_then(Value::as_u64)
        .unwrap_or(1024 * 1024) as usize;

    let seq = ACP_TERM_SEQ.fetch_add(1, Ordering::Relaxed);
    let term_id = format!("acp-term-{}-{seq}", std::process::id());
    let log_path = std::env::temp_dir().join(format!("tylos_acp_term_{}_{seq}.log", std::process::id()));

    let full_cmd_preview = if args.is_empty() {
        raw_cmd.to_string()
    } else {
        format!("{raw_cmd} {}", args.join(" "))
    };
    if let tylos_ai::sandbox::ToolPolicyDecision::Deny(reason) =
        tylos_ai::sandbox::evaluate_tool_policy(
            "run_command",
            &json!({ "command": full_cmd_preview }).to_string(),
            false,
            &ctx.permission_policy,
        )
    {
        bail!("{reason}");
    }
    {
        let hook_root = ctx.workspace_root.clone();
        let cmd_preview_bg = full_cmd_preview.clone();
        let hook_res = tokio::task::spawn_blocking(move || {
            tylos_workspace::run_lifecycle_hooks(
                &hook_root,
                tylos_workspace::HookEventKind::PreToolUse,
                Some("run_command"),
                &json!({ "event": "pre_tool_use", "tier": "acp", "tool_name": "run_command", "command": cmd_preview_bg }),
            )
        })
        .await
        .unwrap_or_default();
        if let Some(blocker) = hook_res.into_iter().find(|r| r.blocked) {
            bail!(
                "Command blocked by PreToolUse hook `{}`: {}",
                blocker.command,
                blocker.stderr.trim()
            );
        }
    }

    let (program, cmd_args) = if args.is_empty() && raw_cmd.chars().any(char::is_whitespace) {
        #[cfg(windows)]
        {
            ("cmd.exe".to_string(), vec!["/C".to_string(), raw_cmd.to_string()])
        }
        #[cfg(not(windows))]
        {
            ("sh".to_string(), vec!["-c".to_string(), raw_cmd.to_string()])
        }
    } else {
        (raw_cmd.to_string(), args)
    };

    let (session, _rx) = TerminalSession::spawn_command(TerminalSpawnOptions {
        session_id: None,
        log_path_override: Some(log_path.clone()),
        cwd: cwd.clone(),
        program,
        args: cmd_args,
        env: env_pairs,
        env_remove: if ctx.permission_policy.enable_terminal_sandbox {
            tylos_ai::sandbox::sensitive_env_vars_to_strip()
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            Vec::new()
        },
        rows: 32,
        cols: 120,
        prompt_patterns: Vec::new(),
    })?;

    tylos_terminal::AgentJobRegistry::global().register_job(tylos_terminal::RegisterAgentJob {
        job_id: Some(term_id.clone()),
        task_id: Some(ctx.task_id.clone()),
        command: full_cmd_preview,
        cwd,
        source: "acp".to_string(),
        is_background: true,
        session: Arc::clone(&session),
        log_path: Some(log_path.clone()),
    });

    let managed = Arc::new(ManagedAcpTerminal {
        session,
        log_path,
        output_byte_limit,
    });
    ctx.terminals.lock().await.insert(term_id.clone(), managed);

    Ok(json!({ "terminalId": term_id }))
}

async fn get_managed_terminal(
    ctx: &IncomingRequestCtx,
    params: &Value,
) -> Result<Arc<ManagedAcpTerminal>> {
    let term_id = params
        .get("terminalId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'terminalId'"))?;
    ctx.terminals
        .lock()
        .await
        .get(term_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("unknown terminalId '{term_id}'"))
}

async fn handle_terminal_output(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    let term = get_managed_terminal(ctx, params).await?;
    let mut output = read_persisted_log_from(&term.log_path, 2000).unwrap_or_default();
    if output.is_empty() {
        output = term.session.visible_plain_text();
    }
    let mut truncated = false;
    if output.len() > term.output_byte_limit {
        let mut start = output.len() - term.output_byte_limit;
        while start < output.len() && !output.is_char_boundary(start) {
            start += 1;
        }
        output = output[start..].to_string();
        truncated = true;
    }
    let exit_status = if term.session.is_exited() {
        let code = term.session.exit_code();
        json!({ "exitCode": code })
    } else {
        Value::Null
    };

    Ok(json!({
        "output": output,
        "truncated": truncated,
        "exitStatus": exit_status,
    }))
}

async fn handle_terminal_wait(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    use futures_util::StreamExt;
    let term = get_managed_terminal(ctx, params).await?;
    let mut status_rx = term.session.subscribe_status();
    let mut observed_code = term.session.exit_code();
    if !term.session.is_exited() {
        loop {
            tokio::select! {
                biased;
                _ = ctx.stop_notify.notified() => break,
                ev_opt = status_rx.next() => {
                    let Some(ev) = ev_opt else { break };
                    if ev.status == TerminalStatus::Exited {
                        observed_code = ev.exit_code.or_else(|| term.session.exit_code());
                        break;
                    }
                }
            }
        }
    }
    let code = observed_code.or_else(|| term.session.exit_code());
    Ok(json!({ "exitCode": code }))
}

async fn handle_terminal_kill(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    let term_id = params
        .get("terminalId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let term = get_managed_terminal(ctx, params).await?;
    term.session.kill();
    if !term_id.is_empty() {
        tylos_terminal::AgentJobRegistry::global().mark_killed(term_id);
    }
    Ok(json!({}))
}

async fn handle_terminal_release(ctx: &IncomingRequestCtx, params: &Value) -> Result<Value> {
    let term_id = params
        .get("terminalId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing 'terminalId'"))?;
    ctx.terminals.lock().await.remove(term_id);
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::AgentProfile;
    use std::io::{BufRead, Write};

    /// Pure-Rust stdio mock ACP server entrypoint invoked via `current_exe()` when
    /// `TYLOS_MOCK_ACP_ROLE=server` is set. Returns immediately during normal test runs.
    #[test]
    fn mock_acp_server_entry() {
        if std::env::var("TYLOS_MOCK_ACP_ROLE").as_deref() != Ok("server") {
            return;
        }

        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let mut stdin_lines = stdin.lock().lines();

        while let Some(line_res) = stdin_lines.next() {
            let Ok(line) = line_res else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                continue;
            };
            let id = msg.get("id").cloned().unwrap_or(Value::Null);

            match method {
                "initialize" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": { "name": "MockACP", "version": "1.0.0" },
                            "agentCapabilities": { "loadSession": true }
                        }
                    });
                    writeln!(out, "{resp}").unwrap();
                    out.flush().unwrap();
                }
                "session/load" => {
                    // Simulate adapters like `agy acp` that replay prior turns over `session/update`
                    // before returning the `session/load` result.
                    let sid = msg["params"]["sessionId"].as_str().unwrap_or("mock-sess-42");
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "STALE_REPLAYED_HISTORY" }
                                }
                            }
                        })
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                }
                            }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();
                }
                "session/new" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessionId": "mock-sess-42" }
                    });
                    writeln!(out, "{resp}").unwrap();
                    out.flush().unwrap();
                }
                "session/prompt" => {
                    // 1. Thinking + Markdown stream
                    for update in [
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "mock-sess-42",
                                "update": {
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": { "type": "text", "text": "Checking files..." }
                                }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "mock-sess-42",
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "tc-1",
                                    "title": "Read README",
                                    "kind": "read",
                                    "status": "in_progress",
                                    "rawInput": { "path": "README.md" }
                                }
                            }
                        }),
                    ] {
                        writeln!(out, "{update}").unwrap();
                    }
                    out.flush().unwrap();

                    // 2. Test fs/read_text_file capability (confined) + path escape rejection
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "fs-read-ok",
                            "method": "fs/read_text_file",
                            "params": { "sessionId": "mock-sess-42", "path": "README.md" }
                        })
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "fs-read-escape",
                            "method": "fs/read_text_file",
                            "params": { "sessionId": "mock-sess-42", "path": "../secret.txt" }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();

                    // Read two fs responses from stdin
                    let mut fs_ok_content = String::new();
                    let mut fs_escape_rejected = false;
                    for _ in 0..2 {
                        if let Some(Ok(rline)) = stdin_lines.next()
                            && let Ok(rval) = serde_json::from_str::<Value>(&rline)
                        {
                            match rval.get("id").and_then(Value::as_str) {
                                Some("fs-read-ok") => {
                                    fs_ok_content = rval["result"]["content"]
                                        .as_str()
                                        .unwrap_or("")
                                        .to_string();
                                }
                                Some("fs-read-escape") => {
                                    fs_escape_rejected = rval.get("error").is_some();
                                }
                                _ => {}
                            }
                        }
                    }

                    // 3. Request permission from client
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "perm-1",
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": "mock-sess-42",
                                "toolCall": {
                                    "toolCallId": "tc-write",
                                    "title": "Write output.txt",
                                    "kind": "edit",
                                    "rawInput": { "path": "output.txt" }
                                },
                                "options": [
                                    { "optionId": "allow-once-id", "name": "Allow Once", "kind": "allow_once" },
                                    { "optionId": "reject-once-id", "name": "Reject", "kind": "reject_once" }
                                ]
                            }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();

                    let mut chosen_opt = String::new();
                    if let Some(Ok(pline)) = stdin_lines.next()
                        && let Ok(pval) = serde_json::from_str::<Value>(&pline)
                    {
                        chosen_opt = pval["result"]["outcome"]["optionId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                    }

                    // 3b. Exercise fs/write_text_file and terminal/*
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "fs-write-ok",
                            "method": "fs/write_text_file",
                            "params": { "sessionId": "mock-sess-42", "path": "acp_out.txt", "content": "written-by-acp" }
                        })
                    )
                    .unwrap();
                    #[cfg(windows)]
                    let (t_cmd, t_args) = ("cmd.exe", vec!["/C", "echo ACP_TERM_OK"]);
                    #[cfg(not(windows))]
                    let (t_cmd, t_args) = ("sh", vec!["-c", "echo ACP_TERM_OK"]);
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "term-create",
                            "method": "terminal/create",
                            "params": { "sessionId": "mock-sess-42", "command": t_cmd, "args": t_args }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();

                    let mut term_id = String::new();
                    for _ in 0..2 {
                        if let Some(Ok(rline)) = stdin_lines.next()
                            && let Ok(rval) = serde_json::from_str::<Value>(&rline)
                            && rval.get("id").and_then(Value::as_str) == Some("term-create")
                        {
                            term_id = rval["result"]["terminalId"].as_str().unwrap_or("").to_string();
                        }
                    }

                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "term-wait",
                            "method": "terminal/wait_for_exit",
                            "params": { "sessionId": "mock-sess-42", "terminalId": term_id }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();
                    let _ = stdin_lines.next();

                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "term-out",
                            "method": "terminal/output",
                            "params": { "sessionId": "mock-sess-42", "terminalId": term_id }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();

                    let mut term_output = String::new();
                    if let Some(Ok(oline)) = stdin_lines.next()
                        && let Ok(oval) = serde_json::from_str::<Value>(&oline)
                    {
                        term_output = oval["result"]["output"].as_str().unwrap_or("").to_string();
                    }

                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": "term-rel",
                            "method": "terminal/release",
                            "params": { "sessionId": "mock-sess-42", "terminalId": term_id }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();
                    let _ = stdin_lines.next();

                    // 4. Emit tool completion + markdown delta + prompt response
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "mock-sess-42",
                                "update": {
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": "tc-1",
                                    "status": "completed",
                                    "rawOutput": format!("read={fs_ok_content};escape_blocked={fs_escape_rejected};perm={chosen_opt};term={}", term_output.trim())
                                }
                            }
                        })
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "mock-sess-42",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("Done ({chosen_opt})") }
                                }
                            }
                        })
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        })
                    )
                    .unwrap();
                    out.flush().unwrap();
                }
                "session/cancel" => {}
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn acp_handshake_streaming_permission_and_fs_confinement() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("tylos_acp_test_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("README.md"), "Hello Tylos ACP").unwrap();

        let exe = std::env::current_exe().unwrap();
        let mut env = HashMap::new();
        env.insert("TYLOS_MOCK_ACP_ROLE".to_string(), "server".to_string());

        let profile = AgentProfile {
            id: "mock-acp".to_string(),
            name: "Mock ACP".to_string(),
            tier: AgentTier::Acp,
            command: Some(exe.to_string_lossy().into_owned()),
            args: vec![
                "--exact".to_string(),
                "acp::tests::mock_acp_server_entry".to_string(),
                "--nocapture".to_string(),
            ],
            env,
            llm_config: None,
            is_builtin: false,
            available_hint: None,
        };

        let bus = AgentEventBus::new(128);
        let mut rx = bus.subscribe();

        let driver = AcpAgentDriver::new();
        let ctx = AgentSessionContext::new("task-acp-1", "thread-acp-1", workspace.clone(), profile, bus);
        let handle = driver.start_session(ctx).await.unwrap();
        assert_eq!(handle.status(), AgentStatus::Idle);

        // Spawn prompt on background task so we can answer PermissionRequired asynchronously.
        let handle_prompt = Arc::clone(&handle);
        let prompt_fut = tokio::spawn(async move { handle_prompt.send_prompt("Inspect README").await });

        let mut saw_thinking = false;
        let mut saw_markdown = String::new();
        let mut saw_tool_output = String::new();
        let mut saw_turn_done = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                Ok(Ok(ev)) => match ev {
                    AgentEvent::ThinkingDelta { delta, .. } => {
                        if delta.contains("Checking files") {
                            saw_thinking = true;
                        }
                    }
                    AgentEvent::MarkdownDelta { delta, .. } => {
                        saw_markdown.push_str(&delta);
                    }
                    AgentEvent::ToolCallUpdate {
                        status: ToolCallStatus::Completed,
                        output: Some(out),
                        ..
                    } => {
                        saw_tool_output = out;
                    }
                    AgentEvent::PermissionRequired { request_id, .. } => {
                        handle
                            .respond_permission(&request_id, PermissionDecision::ApproveOnce)
                            .await
                            .unwrap();
                    }
                    AgentEvent::TurnCompleted { .. } => {
                        saw_turn_done = true;
                        break;
                    }
                    _ => {}
                },
                Ok(Err(_)) => break,
                Err(_) => panic!("timed out waiting for ACP event"),
            }
        }

        prompt_fut.await.unwrap().unwrap();
        assert!(saw_thinking);
        assert!(saw_turn_done);
        assert!(saw_markdown.contains("Done (allow-once-id)"));
        assert!(saw_tool_output.contains("read=Hello Tylos ACP"));
        assert!(saw_tool_output.contains("escape_blocked=true"));
        assert!(saw_tool_output.contains("perm=allow-once-id"));
        assert!(saw_tool_output.contains("ACP_TERM_OK"));
        assert_eq!(fs::read_to_string(workspace.join("acp_out.txt")).unwrap(), "written-by-acp");

        handle.stop().await.unwrap();
        assert_eq!(handle.status(), AgentStatus::Exited);
        let _ = fs::remove_dir_all(workspace);
    }

    #[test]
    fn multi_root_confinement_allows_sibling_roots_and_blocks_outside() {
        let base = std::env::temp_dir().join(format!(
            "tylos_acp_multiroot_{}",
            std::process::id()
        ));
        let root_a = base.join("repo-a");
        let root_b = base.join("repo-b");
        let outside = base.join("outside");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let file_b = root_b.join("service.rs");
        let file_out = outside.join("secret.txt");
        fs::write(&file_b, "pub fn hi() {}").unwrap();
        fs::write(&file_out, "secret").unwrap();

        let canon_a = dunce_canonicalize(&root_a);
        let canon_b = dunce_canonicalize(&root_b);
        let allowed = vec![canon_a.clone(), canon_b.clone()];

        let ok = resolve_confined_workspace_path(
            &root_a,
            &canon_a,
            &allowed,
            &file_b.to_string_lossy(),
            true,
        );
        assert!(ok.is_ok(), "sibling workspace root should be readable");

        let blocked = resolve_confined_workspace_path(
            &root_a,
            &canon_a,
            &allowed,
            &file_out.to_string_lossy(),
            true,
        );
        assert!(blocked.is_err(), "path outside all workspace roots must be blocked");

        let preamble = format_multi_root_workspace_preamble(
            Some("portal-workspace"),
            &[root_a.clone(), root_b.clone()],
        )
        .expect("multi-root preamble expected");
        assert!(preamble.contains("portal-workspace"));
        assert!(preamble.contains("repo-a"));
        assert!(preamble.contains("repo-b"));

        let recap = format_conversation_history_recap(
            &[
                tylos_workspace::PersistedMessage {
                    id: "1".into(),
                    role: tylos_workspace::PersistedMessageRole::User,
                    content: "Check auth bug".into(),
                    ..Default::default()
                },
                tylos_workspace::PersistedMessage {
                    id: "2".into(),
                    role: tylos_workspace::PersistedMessageRole::Assistant,
                    content: "Found null check in login.ts".into(),
                    ..Default::default()
                },
            ],
            4000,
        )
        .expect("history recap expected");
        assert!(recap.contains("[User]: Check auth bug"));
        assert!(recap.contains("[Assistant]: Found null check in login.ts"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolves_acp_mode_ids_safely_against_server_modes() {
        let agy_modes = vec![
            "default".to_string(),
            "accept-edits".to_string(),
            "auto".to_string(),
            "plan".to_string(),
        ];
        // `agy acp` rejects `"agent"` and `"ask"` with -32602; both must be skipped cleanly.
        assert_eq!(resolve_acp_mode_id("agent", &agy_modes), None);
        assert_eq!(resolve_acp_mode_id("ask", &agy_modes), None);
        assert_eq!(resolve_acp_mode_id("plan", &agy_modes), Some("plan".to_string()));
        assert_eq!(resolve_acp_mode_id("PLAN", &agy_modes), Some("plan".to_string()));
        // When server doesn't advertise modes, skip default `"agent"` no-op.
        assert_eq!(resolve_acp_mode_id("agent", &[]), None);
        assert_eq!(resolve_acp_mode_id("plan", &[]), Some("plan".to_string()));
    }

    #[tokio::test]
    async fn acp_session_load_suppresses_replayed_history_updates() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!(
            "tylos_acp_load_test_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&workspace).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut env = HashMap::new();
        env.insert("TYLOS_MOCK_ACP_ROLE".to_string(), "server".to_string());
        let profile = AgentProfile {
            id: "mock-acp".to_string(),
            name: "Mock ACP".to_string(),
            tier: AgentTier::Acp,
            command: Some(exe.to_string_lossy().into_owned()),
            args: vec![
                "--exact".to_string(),
                "acp::tests::mock_acp_server_entry".to_string(),
                "--nocapture".to_string(),
            ],
            env,
            llm_config: None,
            is_builtin: false,
            available_hint: None,
        };
        let bus = AgentEventBus::new(64);
        let mut rx = bus.subscribe();
        let mut ctx = AgentSessionContext::new(
            "task-load-1",
            "thread-load-1",
            workspace.clone(),
            profile,
            bus,
        );
        ctx.resume_session_id = Some("resumed-sid-99".to_string());
        let handle = AcpAgentDriver::new().start_session(ctx).await.unwrap();
        assert_eq!(handle.external_session_id().as_deref(), Some("resumed-sid-99"));
        // Calling set_mode("agent") must be a fast no-op against `agy`-style availableModes.
        handle.set_mode("agent").await.unwrap();

        // Drain any immediate events — must NOT contain STALE_REPLAYED_HISTORY or premature Idle!
        let mut saw_stale = false;
        let mut saw_premature_idle = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::MarkdownDelta { delta, .. } if delta.contains("STALE_REPLAYED_HISTORY") => {
                    saw_stale = true;
                }
                AgentEvent::StatusChanged {
                    status: AgentStatus::Idle,
                    ..
                } => {
                    saw_premature_idle = true;
                }
                _ => {}
            }
        }
        assert!(!saw_stale, "replayed session/load notifications must be suppressed");
        assert!(
            !saw_premature_idle,
            "spawn must not broadcast premature Idle status before first prompt"
        );

        handle.stop().await.unwrap();
        let _ = fs::remove_dir_all(&workspace);
    }
}
