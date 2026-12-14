//! Tier 2 Managed Agent PTY driver running interactive CLIs (`claude`, `codex`,
//! `agy`, `opencode`, `aider`, custom BYOS CLIs) inside `tylos-terminal`.

use crate::driver::{
    AgentDriver, AgentEvent, AgentEventBus, AgentSessionContext, AgentSessionHandle, AgentStatus,
    AgentTier, BoxFuture, ENV_REMOVE_SENTINEL, PermissionDecision,
    format_conversation_history_recap,
};
use anyhow::{Result, bail};
use futures_util::StreamExt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio::sync::Notify;
use tylos_terminal::{TerminalSession, TerminalSpawnOptions, TerminalStatus, session_log_path};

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

fn map_terminal_status(ts: TerminalStatus) -> AgentStatus {
    match ts {
        TerminalStatus::Working => AgentStatus::Working,
        TerminalStatus::WaitingForInput => AgentStatus::WaitingForInput,
        TerminalStatus::Idle => AgentStatus::Idle,
        TerminalStatus::Exited => AgentStatus::Exited,
    }
}

/// Tier 2 driver wrapping `tylos_terminal::TerminalSession::spawn_command`.
#[derive(Debug, Default, Clone)]
pub struct PtyAgentDriver;

impl PtyAgentDriver {
    pub fn new() -> Self {
        Self
    }
}

impl AgentDriver for PtyAgentDriver {
    fn tier(&self) -> AgentTier {
        AgentTier::ManagedPty
    }

    fn start_session<'a>(
        &'a self,
        ctx: AgentSessionContext,
    ) -> BoxFuture<'a, Result<Arc<dyn AgentSessionHandle>>> {
        Box::pin(async move {
            let handle = PtySessionHandle::spawn(ctx).await?;
            Ok(handle as Arc<dyn AgentSessionHandle>)
        })
    }
}

/// Live handle to a Tier 2 Managed PTY CLI session.
pub struct PtySessionHandle {
    task_id: String,
    thread_id: String,
    event_bus: AgentEventBus,
    session: StdMutex<Option<Arc<TerminalSession>>>,
    log_path: PathBuf,
    pending_first_turn_prefix: StdMutex<Option<String>>,
    status: Arc<AtomicU8>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
}

impl PtySessionHandle {
    pub async fn spawn(ctx: AgentSessionContext) -> Result<Arc<Self>> {
        let program = ctx
            .profile
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Managed PTY profile '{}' has no executable command configured",
                    ctx.profile.id
                )
            })?
            .to_string();

        let mut env_pairs: Vec<(String, String)> = Vec::new();
        let mut env_remove: Vec<String> = Vec::new();
        for (k, v) in &ctx.profile.env {
            if v == ENV_REMOVE_SENTINEL {
                env_remove.push(k.clone());
            } else {
                env_pairs.push((k.clone(), v.clone()));
            }
        }

        let log_path = ctx
            .log_path_override
            .clone()
            .unwrap_or_else(|| session_log_path(&ctx.thread_id));
        let initial_log_offset: u64 = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);

        let mut args = ctx.profile.args.clone();
        let mut resumed_native = false;
        if let Some(resume_id) = ctx
            .resume_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let lower_prog = program.to_ascii_lowercase();
            let already_resuming = args
                .iter()
                .any(|a| a == "--resume" || a == "--conversation" || a == "resume" || a == "-r");
            if !already_resuming {
                if lower_prog.contains("agy") {
                    args.push("--conversation".to_string());
                    args.push(resume_id.to_string());
                    resumed_native = true;
                } else if lower_prog.contains("claude") {
                    args.push("--resume".to_string());
                    args.push(resume_id.to_string());
                    resumed_native = true;
                } else if lower_prog.contains("codex") {
                    args.push("resume".to_string());
                    args.push(resume_id.to_string());
                    resumed_native = true;
                }
            }
        }

        // For cross-agent handoff into PTY CLIs (no native resume flag), persist any imported
        // conversation history and project chat context to a dedicated handoff file under
        // `%APPDATA%\Tylos\project-context` and send a compact pointer on the first prompt so
        // interactive TUIs never choke on multi-kilobyte pastes.
        let pending_first_turn_prefix = if !resumed_native {
            build_pty_handoff_prefix(&ctx)
        } else {
            None
        };
        if let Some(model_id) = ctx
            .model_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let already_has_model = args
                .iter()
                .any(|a| a == "--model" || a == "-m" || a.starts_with("--model="));
            let lower_prog = program.to_ascii_lowercase();
            let supports_flag = ["agy", "codex", "claude", "gemini", "opencode", "aider"]
                .iter()
                .any(|k| lower_prog.contains(k));
            if !already_has_model && supports_flag {
                args.push("--model".to_string());
                args.push(model_id.to_string());
            }
        }

        let spawn_opts = TerminalSpawnOptions {
            session_id: Some(ctx.thread_id.clone()),
            log_path_override: ctx.log_path_override.clone(),
            cwd: ctx.workspace_root.clone(),
            program,
            args,
            env: env_pairs,
            env_remove,
            rows: ctx.pty_rows.max(12),
            cols: ctx.pty_cols.max(40),
            prompt_patterns: ctx.prompt_patterns.clone(),
        };

        let (term_session, mut pty_rx) = TerminalSession::spawn_command(spawn_opts)?;
        let initial_status = map_terminal_status(term_session.status());
        let mut status_rx = term_session.subscribe_status();

        let status_atom = Arc::new(AtomicU8::new(encode_status(initial_status)));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());

        ctx.event_bus
            .set_status(
                &ctx.task_id,
                &ctx.thread_id,
                initial_status,
                Some("PTY session started".to_string()),
            )
            .await;

        let weak_session: Weak<TerminalSession> = Arc::downgrade(&term_session);

        // Task 1: Forward TerminalStatusEvent -> AgentStatus / AgentEvent::StatusChanged.
        {
            let task_id = ctx.task_id.clone();
            let thread_id = ctx.thread_id.clone();
            let event_bus = ctx.event_bus.clone();
            let status_bg = Arc::clone(&status_atom);
            let stopped_bg = Arc::clone(&stopped);
            let stop_notify_bg = Arc::clone(&stop_notify);
            let log_path_bg = log_path.clone();

            tokio::spawn(async move {
                let mut turn_active = initial_status == AgentStatus::Working;
                let mut last_status = initial_status;
                while !stopped_bg.load(Ordering::SeqCst) {
                    tokio::select! {
                        biased;
                        _ = stop_notify_bg.notified() => break,
                        ev_opt = status_rx.next() => {
                            let Some(ev) = ev_opt else { break };
                            let mapped = map_terminal_status(ev.status);
                            if mapped == last_status && mapped != AgentStatus::Exited {
                                continue;
                            }
                            let was_working = turn_active;
                            last_status = mapped;
                            status_bg.store(encode_status(mapped), Ordering::SeqCst);

                            let reason = match ev.exit_code {
                                Some(code) => Some(format!("{} (code {code})", ev.reason)),
                                None => Some(ev.reason.clone()),
                            };
                            event_bus
                                .set_status(&task_id, &thread_id, mapped, reason)
                                .await;

                            if mapped == AgentStatus::Working {
                                turn_active = true;
                            } else if matches!(mapped, AgentStatus::Idle | AgentStatus::Exited) && was_working {
                                turn_active = false;
                                event_bus.emit(AgentEvent::TurnCompleted {
                                    task_id: task_id.clone(),
                                    thread_id: thread_id.clone(),
                                    summary: Some(ev.reason),
                                });
                            }

                            if mapped == AgentStatus::Exited {
                                // Give ScrollbackLogger a brief moment to finish flushing remaining partial line.
                                let _ = &log_path_bg;
                                break;
                            }
                        }
                    }
                }
            });
        }

        // Task 2: Stream incremental ANSI-stripped output from persisted scrollback log -> Chat View.
        {
            let task_id = ctx.task_id.clone();
            let thread_id = ctx.thread_id.clone();
            let event_bus = ctx.event_bus.clone();
            let stopped_bg = Arc::clone(&stopped);
            let stop_notify_bg = Arc::clone(&stop_notify);
            let log_path_bg = log_path.clone();

            tokio::spawn(async move {
                let mut cursor: u64 = initial_log_offset;
                let mut pty_rx_closed = false;

                loop {
                    let dropped = weak_session
                        .upgrade()
                        .map(|s| s.log_dropped_bytes())
                        .unwrap_or(0);
                    let log_path_for_read = log_path_bg.clone();
                    let read_res = tokio::task::spawn_blocking(move || {
                        let mut cur = cursor;
                        let delta = read_new_log_bytes(&log_path_for_read, &mut cur, dropped);
                        (cur, delta)
                    })
                    .await;
                    if let Ok((next_cur, Some(delta))) = read_res {
                        cursor = next_cur;
                        if !delta.is_empty() {
                            event_bus.emit(AgentEvent::PtyOutputUpdated {
                                task_id: task_id.clone(),
                                thread_id: thread_id.clone(),
                                text_delta: delta.clone(),
                            });
                            event_bus.emit(AgentEvent::MarkdownDelta {
                                task_id: task_id.clone(),
                                thread_id: thread_id.clone(),
                                delta,
                            });
                        }
                    } else if let Ok((next_cur, None)) = read_res {
                        cursor = next_cur;
                    }

                    if stopped_bg.load(Ordering::SeqCst)
                        || weak_session
                            .upgrade()
                            .is_none_or(|s| s.is_exited())
                    {
                        // Final sweep after exit/flush.
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        let dropped = weak_session
                            .upgrade()
                            .map(|s| s.log_dropped_bytes())
                            .unwrap_or(0);
                        let log_path_for_read = log_path_bg.clone();
                        if let Ok((next_cur, Some(delta))) =
                            tokio::task::spawn_blocking(move || {
                                let mut cur = cursor;
                                let delta =
                                    read_new_log_bytes(&log_path_for_read, &mut cur, dropped);
                                (cur, delta)
                            })
                            .await
                        {
                            cursor = next_cur;
                            if !delta.is_empty() {
                                event_bus.emit(AgentEvent::PtyOutputUpdated {
                                    task_id: task_id.clone(),
                                    thread_id: thread_id.clone(),
                                    text_delta: delta.clone(),
                                });
                                event_bus.emit(AgentEvent::MarkdownDelta {
                                    task_id: task_id.clone(),
                                    thread_id: thread_id.clone(),
                                    delta,
                                });
                            }
                        }
                        let _ = cursor;
                        break;
                    }

                    if pty_rx_closed {
                        tokio::select! {
                            biased;
                            _ = stop_notify_bg.notified() => break,
                            _ = tokio::time::sleep(std::time::Duration::from_millis(120)) => {}
                        }
                    } else {
                        tokio::select! {
                            biased;
                            _ = stop_notify_bg.notified() => break,
                            tick = pty_rx.next() => {
                                if tick.is_none() {
                                    pty_rx_closed = true;
                                }
                            }
                            _ = tokio::time::sleep(std::time::Duration::from_millis(120)) => {}
                        }
                    }
                }
            });
        }

        Ok(Arc::new(Self {
            task_id: ctx.task_id,
            thread_id: ctx.thread_id,
            event_bus: ctx.event_bus,
            session: StdMutex::new(Some(term_session)),
            log_path,
            pending_first_turn_prefix: StdMutex::new(pending_first_turn_prefix),
            status: status_atom,
            stopped,
            stop_notify,
        }))
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
}

fn build_pty_handoff_prefix(ctx: &AgentSessionContext) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();
    let proj_ctx_path = tylos_workspace::project_imported_context_path(&ctx.workspace_root);
    if proj_ctx_path.is_file()
        && let Ok(raw) = std::fs::read_to_string(&proj_ctx_path)
        && !raw.trim().is_empty()
    {
        sections.push(format!("# Imported Project Chat Context\n{}", raw.trim()));
    }
    if let Some(recap) = format_conversation_history_recap(&ctx.initial_history, 24_000) {
        sections.push(recap);
    }
    if sections.is_empty() {
        return None;
    }

    let combined = sections.join("\n\n");
    let safe_tid: String = ctx
        .thread_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let handoff_path = tylos_workspace::project_imported_context_dir()
        .join(format!("handoff-{safe_tid}.md"));
    if let Some(parent) = handoff_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&handoff_path, &combined).is_ok() {
        Some(format!(
            "[Prior conversation & imported project context saved at `{}`. Please read it first to continue seamlessly without repeating previous work.]",
            handoff_path.display()
        ))
    } else {
        let compact: String = combined.chars().take(1_600).collect();
        Some(compact)
    }
}

fn read_new_log_bytes(path: &Path, cursor: &mut u64, dropped_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();

    // The on-disk file contains logical stream range `[dropped_bytes .. dropped_bytes + len]`.
    if *cursor < dropped_bytes {
        *cursor = dropped_bytes;
    }
    let file_offset = *cursor - dropped_bytes;
    if file_offset > len {
        // External truncation/rotation without dropped_bytes counter: advance to tail
        // instead of replaying megabytes of historical scrollback.
        *cursor = dropped_bytes + len;
        return None;
    }
    if file_offset == len {
        return None;
    }

    file.seek(SeekFrom::Start(file_offset)).ok()?;
    let mut buf = Vec::with_capacity((len - file_offset) as usize);
    file.read_to_end(&mut buf).ok()?;
    *cursor += buf.len() as u64;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if text.is_empty() { None } else { Some(text) }
}

impl AgentSessionHandle for PtySessionHandle {
    fn task_id(&self) -> &str {
        &self.task_id
    }

    fn thread_id(&self) -> &str {
        &self.thread_id
    }

    fn tier(&self) -> AgentTier {
        AgentTier::ManagedPty
    }

    fn send_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let sess = self
                .pty_session()
                .ok_or_else(|| anyhow::anyhow!("PTY session is stopped"))?;
            if sess.is_exited() {
                bail!("PTY process has already exited");
            }
            let prefix = self
                .pending_first_turn_prefix
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            let effective_prompt: std::borrow::Cow<'_, str> = match prefix {
                Some(p) if !p.trim().is_empty() => {
                    std::borrow::Cow::Owned(format!("{p}\n\n{prompt}"))
                }
                _ => std::borrow::Cow::Borrowed(prompt),
            };
            let mut payload = if effective_prompt.contains('\n') && sess.bracketed_paste() {
                tylos_terminal::encode_bracketed_paste(&effective_prompt, true)
            } else {
                effective_prompt.as_bytes().to_vec()
            };
            if !payload.ends_with(b"\r") && !payload.ends_with(b"\n") {
                payload.push(b'\r');
            }
            sess.write_bytes(&payload);
            Ok(())
        })
    }

    fn respond_permission<'a>(
        &'a self,
        _request_id: &'a str,
        decision: PermissionDecision,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let sess = self
                .pty_session()
                .ok_or_else(|| anyhow::anyhow!("PTY session is stopped"))?;
            let reply: &[u8] = match decision {
                PermissionDecision::ApproveOnce => b"y\r",
                PermissionDecision::ApproveAlways => b"a\r",
                PermissionDecision::Reject => b"n\r",
            };
            sess.write_bytes(reply);
            Ok(())
        })
    }

    fn send_raw_pty<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let sess = self
                .pty_session()
                .ok_or_else(|| anyhow::anyhow!("PTY session is stopped"))?;
            sess.write_bytes(bytes);
            Ok(())
        })
    }

    fn pty_session(&self) -> Option<Arc<TerminalSession>> {
        self.session.lock().ok().and_then(|g| g.clone())
    }

    fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(sess) = self.pty_session() {
                // Send Ctrl+C (ETX) to interrupt current foreground operation in PTY.
                sess.write_bytes(b"\x03");
            }
            Ok(())
        })
    }

    fn stop<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let was_stopped = self.stopped.swap(true, Ordering::SeqCst);
            if let Ok(mut guard) = self.session.lock()
                && let Some(sess) = guard.take()
            {
                sess.kill();
                drop(sess);
            }
            self.stop_notify.notify_waiters();

            if !was_stopped {
                self.status
                    .store(encode_status(AgentStatus::Exited), Ordering::SeqCst);
                self.event_bus
                    .set_status(
                        &self.task_id,
                        &self.thread_id,
                        AgentStatus::Exited,
                        Some("PTY session stopped".to_string()),
                    )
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
    use std::collections::HashMap;
    use std::time::Duration;
    use tylos_terminal::read_persisted_log_from;

    #[tokio::test]
    async fn pty_driver_tracks_status_persists_log_and_emits_clean_output() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tylos_pty_drv_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log_override = dir.join("thread-pty.log");

        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "echo PTY_HELLO_TYLOS & ping -n 2 127.0.0.1 >nul".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "sh".to_string(),
            vec!["-c".to_string(), "echo PTY_HELLO_TYLOS; sleep 0.6".to_string()],
        );

        let profile = AgentProfile {
            id: "test-pty".to_string(),
            name: "Test PTY".to_string(),
            tier: AgentTier::ManagedPty,
            command: Some(program),
            args,
            env: HashMap::new(),
            llm_config: None,
            is_builtin: false,
            available_hint: None,
        };

        let bus = AgentEventBus::new(128);
        let mut rx = bus.subscribe();
        let mut ctx = AgentSessionContext::new("task-pty-1", "thread-pty-1", dir.clone(), profile, bus);
        ctx.log_path_override = Some(log_override.clone());

        let driver = PtyAgentDriver::new();
        let handle = driver.start_session(ctx).await.unwrap();
        assert!(handle.pty_session().is_some());

        let mut saw_exited = false;
        let mut collected_pty_output = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
                Ok(Ok(ev)) => match ev {
                    AgentEvent::PtyOutputUpdated { text_delta, .. } => {
                        collected_pty_output.push_str(&text_delta);
                    }
                    AgentEvent::StatusChanged {
                        status: AgentStatus::Exited,
                        ..
                    } => {
                        saw_exited = true;
                        break;
                    }
                    _ => {}
                },
                Ok(Err(_)) => break,
                Err(_) => break,
            }
        }

        // Wait briefly for final log sweep after exit
        tokio::time::sleep(Duration::from_millis(80)).await;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::PtyOutputUpdated { text_delta, .. } = ev {
                collected_pty_output.push_str(&text_delta);
            }
        }

        assert!(saw_exited, "expected Exited status event");
        assert_eq!(handle.status(), AgentStatus::Exited);
        assert!(
            collected_pty_output.contains("PTY_HELLO_TYLOS"),
            "expected PTY_HELLO_TYLOS in emitted output, got: {collected_pty_output:?}"
        );

        let persisted = read_persisted_log_from(&log_override, 50).unwrap();
        assert!(persisted.contains("PTY_HELLO_TYLOS"));

        handle.stop().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_new_log_bytes_tracks_ring_rotation_without_replaying_history() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "tylos_pty_ring_no_replay_{}_{nanos}.log",
            std::process::id()
        ));

        // Initial write of 100 bytes; reader reads all 100 bytes -> cursor = 100.
        std::fs::write(&path, format!("{}{}", "OLD_".repeat(20), "TAIL_20_BYTES_______")).unwrap();
        let mut cursor = 0u64;
        let first = read_new_log_bytes(&path, &mut cursor, 0).unwrap();
        assert_eq!(first.len(), 100);
        assert_eq!(cursor, 100);

        // Simulate ring rotation: drop first 80 bytes, keep 20 bytes + append 14 new bytes.
        std::fs::write(&path, "TAIL_20_BYTES_______NEW_DELTA_ONLY").unwrap();
        let second = read_new_log_bytes(&path, &mut cursor, 80).unwrap();
        assert_eq!(second, "NEW_DELTA_ONLY");
        assert_eq!(cursor, 114);

        let _ = std::fs::remove_file(&path);
    }
}
