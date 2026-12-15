//! Headless `tylosd` daemon server and `AgentManager` orchestrating persistent
//! multi-tier agent sessions, git worktrees, SQLite WAL task stores, event journal,
//! scheduled automations, and multi-client IPC v2.

pub mod journal;
pub mod scheduler;

use anyhow::{Context, Result, bail};
use journal::{EventJournal, event_matches_task};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, broadcast, watch};
use tylos_agent::{
    AgentEvent, AgentEventBus, AgentProfile, AgentRegistry, AgentSessionContext,
    AgentSessionHandle, AgentStatus, AgentTier, PermissionDecision, ToolCallStatus,
    build_artifacts_and_plan_handoff_message, start_agent_session,
};
use tylos_git::{
    WorktreeDiffSummary, WorktreeSetupOptions, create_worktree, default_worktree_path,
    diff_worktree_vs_base, local_worktree_path, merge_worktree_branch, prune_worktrees,
    remove_worktree,
};
use tylos_ipc::{
    DaemonEvent, DaemonRequest, DaemonResponse, IPC_PROTOCOL_VERSION, IpcConnection, IpcEndpoint,
    MergeTaskParams, PendingPermissionInfo, StartTaskParams, TaskSummary,
};
use tylos_lsp::LspManager;
use tylos_terminal::{read_persisted_log_from, session_log_path};
use tylos_workspace::{
    AgentTaskRecord, AgentTaskStore, AgentThreadMode, AgentThreadRecord, PersistedMessage,
    PersistedMessageRole, PersistedTaskStatus, PersistedToolCall, ProjectConfig, ProjectEntry,
    ProjectRegistry, ReviewAnnotation, TaskWorkspaceKind, TylosDatabase,
    TylosSettings, VerificationSummary, WorktreeRootMode, dunce_canonicalize, load_settings_from,
    tylos_config_dir,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TASK_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn base36_encode(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::with_capacity(14);
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

fn commit_dirty_worktree_if_needed(worktree_path: &Path, commit_message: &str) -> Result<()> {
    let status = tylos_git::worktree_status_summary(worktree_path, None)?;
    if status.dirty_files == 0 {
        return Ok(());
    }
    tylos_git::stage_all_safe_for_agent(worktree_path)?;
    if !tylos_git::has_staged_changes(worktree_path)? {
        return Ok(());
    }
    let _ = tylos_git::commit(worktree_path, commit_message)?;
    Ok(())
}

fn sanitize_component(raw: &str) -> String {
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

fn current_git_branch(repo_root: &Path) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo_root)
        .args(["symbolic-ref", "--short", "HEAD"]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if name.is_empty() { None } else { Some(name) }
}

fn derive_task_title(prompt: &str, explicit: Option<&str>) -> String {
    if let Some(t) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return t.to_string();
    }
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Agent Task");
    let mut out: String = first_line.chars().take(60).collect();
    if first_line.chars().count() > 60 {
        out.push_str("...");
    }
    out
}

/// Configuration for starting a `tylosd` daemon server instance.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub endpoint: IpcEndpoint,
    pub config_dir_override: Option<PathBuf>,
    pub log_dir_override: Option<PathBuf>,
    pub extra_profiles: Vec<AgentProfile>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            endpoint: IpcEndpoint::default_endpoint(),
            config_dir_override: None,
            log_dir_override: None,
            extra_profiles: Vec::new(),
        }
    }
}

impl DaemonConfig {
    fn config_dir(&self) -> PathBuf {
        self.config_dir_override
            .clone()
            .unwrap_or_else(tylos_config_dir)
    }

    fn settings_path(&self) -> PathBuf {
        self.config_dir().join("settings.toml")
    }

    fn session_log_file(&self, session_log_id: &str) -> PathBuf {
        if let Some(dir) = &self.log_dir_override {
            dir.join(format!("{}.log", sanitize_component(session_log_id)))
        } else {
            session_log_path(session_log_id)
        }
    }
}

struct DaemonState {
    projects: ProjectRegistry,
    stores: HashMap<String, AgentTaskStore>,
    task_project_index: HashMap<String, String>,
}

impl DaemonState {
    fn load_from_db(db: &TylosDatabase) -> Result<Self> {
        let projects = db.load_projects()?;
        let mut stores = db.load_all_stores()?;
        let mut task_project_index = HashMap::new();
        let empty_live = HashSet::new();

        for proj in &projects.projects {
            let store = stores
                .entry(proj.id.clone())
                .or_insert_with(|| AgentTaskStore {
                    project_id: proj.id.clone(),
                    tasks: Vec::new(),
                });
            if store.project_id.is_empty() {
                store.project_id = proj.id.clone();
            }
            if store.reconcile_stale_tasks(&empty_live) {
                db.save_project_store(store)?;
            }
            for task in &store.tasks {
                task_project_index.insert(task.id.clone(), proj.id.clone());
            }
        }

        // Also index any tasks whose project was registered in legacy stores.
        for (pid, store) in &mut stores {
            if store.reconcile_stale_tasks(&empty_live) {
                let _ = db.save_project_store(store);
            }
            for task in &store.tasks {
                task_project_index
                    .entry(task.id.clone())
                    .or_insert_with(|| pid.clone());
            }
        }

        Ok(Self {
            projects,
            stores,
            task_project_index,
        })
    }

    fn get_task_mut(&mut self, task_id: &str) -> Option<(&str, &mut AgentTaskRecord)> {
        let project_id = self.task_project_index.get(task_id)?.as_str();
        let store = self.stores.get_mut(project_id)?;
        let task = store.find_task_mut(task_id)?;
        Some((project_id, task))
    }

    fn get_task(&self, task_id: &str) -> Option<(&str, &AgentTaskRecord)> {
        let project_id = self.task_project_index.get(task_id)?.as_str();
        let store = self.stores.get(project_id)?;
        let task = store.find_task(task_id)?;
        Some((project_id, task))
    }
}

/// Central daemon coordinator managing live agent sessions, SQLite WAL persistence,
/// sequenced event journal, scheduler, and multi-client IPC v2.
pub struct AgentManager {
    config: DaemonConfig,
    db: Arc<TylosDatabase>,
    start_time: Instant,
    event_bus: AgentEventBus,
    journal: Arc<EventJournal>,
    daemon_events_tx: broadcast::Sender<(u64, DaemonEvent)>,
    state: RwLock<DaemonState>,
    sessions: RwLock<HashMap<String, Arc<dyn AgentSessionHandle>>>,
    pending_permissions: RwLock<HashMap<String, Vec<PendingPermissionInfo>>>,
    prompt_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    respawn_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    lsp_manager: Arc<LspManager>,
    diagnostics_cache: tylos_ai::DiagnosticsCache,
    shutting_down: AtomicBool,
    forwarder_gate: Mutex<()>,
    shutdown_tx: watch::Sender<bool>,
}

impl AgentManager {
    pub fn new(config: DaemonConfig, shutdown_tx: watch::Sender<bool>) -> Result<Arc<Self>> {
        let db = Arc::new(TylosDatabase::open_in_dir(&config.config_dir())?);
        let state = DaemonState::load_from_db(&db)?;
        let event_bus = AgentEventBus::new(1024);
        let journal = Arc::new(EventJournal::default());
        let (daemon_events_tx, _) = broadcast::channel(2048);
        let settings = load_settings_from(&config.settings_path());
        let (lsp_manager, mut diag_rx) = LspManager::new(&settings.lsp_servers, &[]);
        let diagnostics_cache: tylos_ai::DiagnosticsCache =
            Arc::new(std::sync::RwLock::new(HashMap::new()));
        let diag_cache_bg = Arc::clone(&diagnostics_cache);
        tokio::spawn(async move {
            while let Ok(ev) = diag_rx.recv().await {
                if let Ok(mut guard) = diag_cache_bg.write() {
                    guard.insert(ev.path, ev.diagnostics);
                }
            }
        });

        let mgr = Arc::new(Self {
            config,
            db,
            start_time: Instant::now(),
            event_bus,
            journal,
            daemon_events_tx,
            state: RwLock::new(state),
            sessions: RwLock::new(HashMap::new()),
            pending_permissions: RwLock::new(HashMap::new()),
            prompt_locks: Mutex::new(HashMap::new()),
            respawn_locks: Mutex::new(HashMap::new()),
            lsp_manager,
            diagnostics_cache,
            shutting_down: AtomicBool::new(false),
            forwarder_gate: Mutex::new(()),
            shutdown_tx,
        });

        let mgr_bg = Arc::clone(&mgr);
        let mut fwd_shutdown = mgr.shutdown_tx.subscribe();
        tokio::spawn(async move {
            mgr_bg.run_event_forwarder(&mut fwd_shutdown).await;
        });

        let mgr_sched = Arc::clone(&mgr);
        let mut sched_shutdown = mgr.shutdown_tx.subscribe();
        tokio::spawn(async move {
            mgr_sched.run_scheduler_loop(&mut sched_shutdown).await;
        });

        Ok(mgr)
    }

    pub fn subscribe_daemon_events(&self) -> broadcast::Receiver<(u64, DaemonEvent)> {
        self.daemon_events_tx.subscribe()
    }

    pub fn replay_since(&self, since_seq: u64, task_filter: Option<&str>) -> Vec<(u64, DaemonEvent)> {
        self.journal.replay_since(since_seq, task_filter)
    }

    fn emit_daemon_event(&self, ev: DaemonEvent) -> u64 {
        let (seq, stamped) = self.journal.record_stamped(ev);
        let _ = self.daemon_events_tx.send((seq, stamped));
        seq
    }

    async fn persist_task_off_lock(&self, task: AgentTaskRecord) {
        let db = Arc::clone(&self.db);
        let tid = task.id.clone();
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || db.upsert_task(&task)).await {
            tracing::warn!(task_id = %tid, error = %err, "failed to persist task to SQLite");
        }
    }

    async fn persist_project_off_lock(&self, project: ProjectEntry) {
        let db = Arc::clone(&self.db);
        let pid = project.id.clone();
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || db.upsert_project(&project)).await
        {
            tracing::warn!(project_id = %pid, error = %err, "failed to persist project to SQLite");
        }
    }

    async fn run_scheduler_loop(self: Arc<Self>, shutdown_rx: &mut watch::Receiver<bool>) {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        interval.tick().await; // skip immediate boot tick
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let db = Arc::clone(&self.db);
                    let schedules = tokio::task::spawn_blocking(move || db.load_schedules())
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or_default();
                    let now = scheduler::now_unix_secs();
                    for mut sched in schedules {
                        if !scheduler::is_schedule_due(&sched, now) {
                            continue;
                        }
                        let params = StartTaskParams {
                            project_root: sched.project_root.clone(),
                            prompt: sched.prompt.clone(),
                            title: Some(format!("[Scheduled] {}", sched.name)),
                            agent_profile_id: sched.agent_profile_id.clone(),
                            base_branch: None,
                            use_worktree: sched.use_worktree,
                            tags: vec!["scheduled".to_string()],
                            ..Default::default()
                        };
                        if let Ok(summary) = self.start_task(params).await {
                            sched.last_task_id = Some(summary.id);
                        }
                        sched.last_run_unix = Some(now);
                        sched.next_run_unix = scheduler::compute_next_run_unix(&sched, now);
                        let db_u = Arc::clone(&self.db);
                        let _ = tokio::task::spawn_blocking(move || db_u.upsert_schedule(&sched)).await;
                    }
                }
            }
        }
    }

    fn build_registry(&self) -> (TylosSettings, AgentRegistry) {
        let settings = load_settings_from(&self.config.settings_path());
        let mut registry = AgentRegistry::from_settings(&settings);
        for extra in &self.config.extra_profiles {
            registry.register_profile(extra.clone());
        }
        (settings, registry)
    }

    async fn prompt_lock_for(&self, task_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.prompt_locks.lock().await;
        Arc::clone(
            locks
                .entry(task_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn respawn_lock_for(&self, task_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.respawn_locks.lock().await;
        Arc::clone(
            locks
                .entry(task_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn merge_mcp_servers(
        global_servers: &[tylos_workspace::McpServerConfig],
        project_servers: &[tylos_workspace::McpServerConfig],
    ) -> Vec<tylos_workspace::McpServerConfig> {
        let mut merged: Vec<tylos_workspace::McpServerConfig> = Vec::new();
        for srv in global_servers.iter().chain(project_servers.iter()) {
            merged.retain(|existing| existing.name != srv.name);
            if srv.enabled {
                merged.push(srv.clone());
            }
        }
        merged
    }

    async fn summarize_task(
        &self,
        task: &AgentTaskRecord,
        project_name: &str,
        live_status: Option<AgentStatus>,
    ) -> TaskSummary {
        let active_thread = task.threads.last();
        let pending_permission_count = self
            .pending_permissions
            .read()
            .await
            .get(&task.id)
            .map(Vec::len)
            .unwrap_or(0);
        let unresolved_annotations_count = task
            .review_annotations
            .iter()
            .filter(|a| !a.resolved)
            .count();
        TaskSummary {
            id: task.id.clone(),
            project_id: task.project_id.clone(),
            project_name: project_name.to_string(),
            repo_root: task.repo_root.clone(),
            title: task.title.clone(),
            prompt: task.prompt.clone(),
            agent_profile_id: task.agent_profile_id.clone(),
            workspace_kind: task.workspace_kind.clone(),
            status: task.status,
            live_status,
            status_note: task.status_note.clone(),
            active_thread_id: active_thread.map(|t| t.id.clone()),
            session_log_id: active_thread.and_then(|t| t.session_log_id.clone()),
            parent_task_id: task.parent_task_id.clone(),
            tags: task.tags.clone(),
            pr_url: task.pr_url.clone(),
            token_usage: task.token_usage,
            pending_permission_count,
            unresolved_annotations_count,
            verification_passed: task.verification.as_ref().map(|v| v.passed),
            diff_additions: task.diff_additions,
            diff_deletions: task.diff_deletions,
            created_at_unix: task.created_at_unix,
            updated_at_unix: task.updated_at_unix,
        }
    }

    async fn run_event_forwarder(self: Arc<Self>, shutdown_rx: &mut watch::Receiver<bool>) {
        let mut rx = self.event_bus.subscribe();
        loop {
            if self.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = rx.recv() => {
                    match res {
                        Ok(ev) => {
                            let _gate = self.forwarder_gate.lock().await;
                            if self.shutting_down.load(Ordering::SeqCst) {
                                break;
                            }
                            self.process_agent_event(&ev).await;
                            self.emit_daemon_event(DaemonEvent::agent(ev));
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!("agent event forwarder lagged by {skipped} events");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    async fn process_agent_event(self: &Arc<Self>, ev: &AgentEvent) {
        // Fast path: raw PTY output chunks do not mutate DaemonState; avoid acquiring any lock.
        if matches!(ev, AgentEvent::PtyOutputUpdated { .. }) {
            return;
        }

        let task_id = ev.task_id();
        let thread_id = ev.thread_id();
        let now = unix_secs();

        // Maintain pending permission table for lossless reconnects.
        match ev {
            AgentEvent::PermissionRequired {
                task_id,
                thread_id,
                request_id,
                tool_name,
                description,
                arguments_json,
            } => {
                let mut guard = self.pending_permissions.write().await;
                let list = guard.entry(task_id.clone()).or_default();
                if !list.iter().any(|p| p.request_id == *request_id) {
                    list.push(PendingPermissionInfo {
                        task_id: task_id.clone(),
                        thread_id: thread_id.clone(),
                        request_id: request_id.clone(),
                        tool_name: tool_name.clone(),
                        description: description.clone(),
                        arguments_json: arguments_json.clone(),
                    });
                }
            }
            AgentEvent::TurnCompleted { task_id, .. } => {
                self.pending_permissions.write().await.remove(task_id);
            }
            AgentEvent::StatusChanged {
                task_id,
                status: AgentStatus::Exited | AgentStatus::Failed,
                ..
            } => {
                self.pending_permissions.write().await.remove(task_id);
                self.sessions.write().await.remove(task_id);
            }
            _ => {}
        }

        let mut should_persist = false;
        let mut task_to_persist: Option<(AgentTaskRecord, String, Option<AgentStatus>)> = None;
        let mut refresh_diff_info: Option<(String, PathBuf, String)> = None;

        {
            let mut state = self.state.write().await;
            let live_status = {
                let sessions = self.sessions.read().await;
                sessions.get(task_id).map(|h| h.status())
            };

            let Some(project_id) = state.task_project_index.get(task_id).cloned() else {
                return;
            };
            let project_name = state
                .projects
                .get(&project_id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| project_id.clone());

            let Some(store) = state.stores.get_mut(&project_id) else {
                return;
            };
            let Some(task) = store.find_task_mut(task_id) else {
                return;
            };

            let ensure_thread = |task: &mut AgentTaskRecord| -> usize {
                if let Some(pos) = task.threads.iter().position(|t| t.id == thread_id) {
                    pos
                } else {
                    task.threads.push(AgentThreadRecord {
                        id: thread_id.to_string(),
                        title: "Main thread".to_string(),
                        mode: AgentThreadMode::Chat,
                        session_log_id: Some(thread_id.to_string()),
                        external_session_id: None,
                        messages: Vec::new(),
                        created_at_unix: now,
                        updated_at_unix: now,
                    });
                    task.threads.len() - 1
                }
            };

            match ev {
                AgentEvent::StatusChanged { status, reason, .. } => {
                    task.status = match status {
                        AgentStatus::Working => PersistedTaskStatus::Running,
                        AgentStatus::WaitingForInput => PersistedTaskStatus::WaitingForInput,
                        AgentStatus::Idle => {
                            if task.status == PersistedTaskStatus::Merged {
                                PersistedTaskStatus::Merged
                            } else if task.diff_additions + task.diff_deletions > 0 {
                                PersistedTaskStatus::ReadyForReview
                            } else {
                                PersistedTaskStatus::Idle
                            }
                        }
                        AgentStatus::Exited => PersistedTaskStatus::Exited,
                        AgentStatus::Failed => PersistedTaskStatus::Failed,
                    };
                    if let Some(r) = reason {
                        task.status_note = Some(r.clone());
                    }
                    task.updated_at_unix = now;
                    should_persist = true;
                }
                AgentEvent::ThinkingDelta { delta, .. } => {
                    let idx = ensure_thread(task);
                    let thread = &mut task.threads[idx];
                    let append_to_last = thread
                        .messages
                        .last()
                        .is_some_and(|m| m.role == PersistedMessageRole::Assistant);
                    if !append_to_last {
                        thread.messages.push(PersistedMessage {
                            id: format!("msg-{now}-{}", thread.messages.len() + 1),
                            role: PersistedMessageRole::Assistant,
                            content: String::new(),
                            thinking: Some(String::new()),
                            tool_calls: Vec::new(),
                            attachments: Vec::new(),
                            timestamp_unix: now,
                        });
                    }
                    if let Some(last) = thread.messages.last_mut() {
                        let buf = last.thinking.get_or_insert_with(String::new);
                        buf.push_str(delta);
                    }
                    thread.updated_at_unix = now;
                    task.updated_at_unix = now;
                }
                AgentEvent::MarkdownDelta { delta, .. } => {
                    let idx = ensure_thread(task);
                    let thread = &mut task.threads[idx];
                    let append_to_last = thread
                        .messages
                        .last()
                        .is_some_and(|m| m.role == PersistedMessageRole::Assistant);
                    if !append_to_last {
                        thread.messages.push(PersistedMessage {
                            id: format!("msg-{now}-{}", thread.messages.len() + 1),
                            role: PersistedMessageRole::Assistant,
                            content: String::new(),
                            thinking: None,
                            tool_calls: Vec::new(),
                            attachments: Vec::new(),
                            timestamp_unix: now,
                        });
                    }
                    if let Some(last) = thread.messages.last_mut() {
                        last.content.push_str(delta);
                    }
                    thread.updated_at_unix = now;
                    task.updated_at_unix = now;
                }
                AgentEvent::ToolCallUpdate {
                    tool_call_id,
                    name,
                    arguments_json,
                    status,
                    output,
                    ..
                } => {
                    let idx = ensure_thread(task);
                    let thread = &mut task.threads[idx];
                    let append_to_last = thread
                        .messages
                        .last()
                        .is_some_and(|m| m.role == PersistedMessageRole::Assistant);
                    if !append_to_last {
                        thread.messages.push(PersistedMessage {
                            id: format!("msg-{now}-{}", thread.messages.len() + 1),
                            role: PersistedMessageRole::Assistant,
                            content: String::new(),
                            thinking: None,
                            tool_calls: Vec::new(),
                            attachments: Vec::new(),
                            timestamp_unix: now,
                        });
                    }
                    if let Some(last) = thread.messages.last_mut() {
                        let status_str = match status {
                            ToolCallStatus::Pending => "pending",
                            ToolCallStatus::Running => "running",
                            ToolCallStatus::Completed => "completed",
                            ToolCallStatus::Failed => "failed",
                        };
                        if let Some(tc) = last.tool_calls.iter_mut().find(|c| c.id == *tool_call_id) {
                            tc.status = status_str.to_string();
                            if !arguments_json.is_empty() {
                                tc.arguments_json = arguments_json.clone();
                            }
                            if output.is_some() {
                                tc.output = output.clone();
                            }
                        } else {
                            last.tool_calls.push(PersistedToolCall {
                                id: tool_call_id.clone(),
                                name: name.clone(),
                                arguments_json: arguments_json.clone(),
                                status: status_str.to_string(),
                                output: output.clone(),
                            });
                        }
                    }
                    thread.updated_at_unix = now;
                    task.updated_at_unix = now;
                    if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
                        should_persist = true;
                    }
                }
                AgentEvent::PermissionRequired { .. } => {
                    task.status = PersistedTaskStatus::WaitingForInput;
                    task.updated_at_unix = now;
                    should_persist = true;
                }
                AgentEvent::PtyOutputUpdated { .. } => {}
                AgentEvent::TurnCompleted { summary, .. } => {
                    if let Some(s) = summary
                        && !s.trim().is_empty()
                    {
                        task.status_note = Some(s.clone());
                    }
                    if task.status == PersistedTaskStatus::Running {
                        task.status = PersistedTaskStatus::Idle;
                    }
                    task.updated_at_unix = now;
                    should_persist = true;
                    if let TaskWorkspaceKind::Worktree {
                        worktree_path,
                        base_branch,
                        ..
                    } = &task.workspace_kind
                    {
                        refresh_diff_info = Some((
                            task.id.clone(),
                            worktree_path.clone(),
                            base_branch.clone(),
                        ));
                    }
                }
                AgentEvent::UsageUpdated {
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    estimated_cost_micros_usd,
                    ..
                } => {
                    task.token_usage.input_tokens =
                        task.token_usage.input_tokens.saturating_add(*input_tokens);
                    task.token_usage.cache_read_tokens = task
                        .token_usage
                        .cache_read_tokens
                        .saturating_add(*cached_input_tokens);
                    task.token_usage.output_tokens =
                        task.token_usage.output_tokens.saturating_add(*output_tokens);
                    task.token_usage.estimated_cost_micros_usd = task
                        .token_usage
                        .estimated_cost_micros_usd
                        .saturating_add(*estimated_cost_micros_usd);
                    task.updated_at_unix = now;
                    should_persist = true;
                }
                AgentEvent::PlanUpdated { steps, .. } => {
                    task.plan_steps = steps.clone();
                    task.updated_at_unix = now;
                    should_persist = true;
                }
                AgentEvent::ArtifactCreated { artifact, .. } => {
                    task.artifacts.push(artifact.clone());
                    task.updated_at_unix = now;
                    should_persist = true;
                }
                AgentEvent::CheckpointCreated { checkpoint, .. } => {
                    task.checkpoints.push(checkpoint.clone());
                    if task.checkpoints.len() > 40 {
                        let excess = task.checkpoints.len() - 40;
                        task.checkpoints.drain(..excess);
                    }
                    task.updated_at_unix = now;
                    should_persist = true;
                }
                AgentEvent::Error { message, .. } => {
                    task.status_note = Some(message.clone());
                    task.updated_at_unix = now;
                    should_persist = true;
                }
            }

            if should_persist {
                task_to_persist = Some((task.clone(), project_name, live_status));
            }
        }

        // Persist to SQLite WAL *outside* the global `DaemonState` write lock.
        if let Some((task_clone, project_name, live_status)) = task_to_persist {
            self.persist_task_off_lock(task_clone.clone()).await;
            let summary = self
                .summarize_task(&task_clone, &project_name, live_status)
                .await;
            self.emit_daemon_event(DaemonEvent::task_updated(summary));
        }

        // Decouple post-turn `git diff` onto a separate task so `run_event_forwarder`
        // NEVER head-of-line blocks other running tasks!
        if let Some((tid, wt_path, base_ref)) = refresh_diff_info {
            let mgr = Arc::clone(self);
            tokio::spawn(async move {
                let Ok(Ok(diff)) =
                    tokio::task::spawn_blocking(move || diff_worktree_vs_base(&wt_path, &base_ref))
                        .await
                else {
                    return;
                };
                let _gate = mgr.forwarder_gate.lock().await;
                if mgr.shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                let task_snap = {
                    let mut state = mgr.state.write().await;
                    let live_status = mgr.sessions.read().await.get(&tid).map(|h| h.status());
                    let Some(project_id) = state.task_project_index.get(&tid).cloned() else {
                        return;
                    };
                    let project_name = state
                        .projects
                        .get(&project_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| project_id.clone());
                    let Some(store) = state.stores.get_mut(&project_id) else {
                        return;
                    };
                    let Some(task) = store.find_task_mut(&tid) else {
                        return;
                    };
                    task.diff_additions = diff.additions;
                    task.diff_deletions = diff.deletions;
                    if diff.files_changed > 0
                        && matches!(
                            task.status,
                            PersistedTaskStatus::Idle | PersistedTaskStatus::Completed
                        )
                    {
                        task.status = PersistedTaskStatus::ReadyForReview;
                    }
                    (task.clone(), project_name, live_status)
                };
                mgr.persist_task_off_lock(task_snap.0.clone()).await;
                let summary = mgr
                    .summarize_task(&task_snap.0, &task_snap.1, task_snap.2)
                    .await;
                mgr.emit_daemon_event(DaemonEvent::task_updated(summary));
            });
        }
    }

    pub async fn handle_request(self: &Arc<Self>, req: DaemonRequest) -> DaemonResponse {
        match req {
            DaemonRequest::Ping => DaemonResponse::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
                protocol_version: IPC_PROTOCOL_VERSION,
                pid: std::process::id(),
                uptime_secs: self.start_time.elapsed().as_secs(),
            },
            DaemonRequest::Shutdown => {
                self.prepare_shutdown().await;
                DaemonResponse::Ok {
                    message: Some("daemon shutting down".to_string()),
                }
            }
            DaemonRequest::ListProjects => {
                let state = self.state.read().await;
                DaemonResponse::ProjectList {
                    projects: state.projects.projects.clone(),
                }
            }
            DaemonRequest::RegisterProject {
                root_path,
                name,
                workspace_file,
                workspace_roots,
            } => {
                let entry = {
                    let mut state = self.state.write().await;
                    let entry = state.projects.register_or_touch_workspace(
                        root_path,
                        name,
                        workspace_file,
                        workspace_roots,
                    );
                    state
                        .stores
                        .entry(entry.id.clone())
                        .or_insert_with(|| AgentTaskStore {
                            project_id: entry.id.clone(),
                            tasks: Vec::new(),
                        });
                    entry
                };
                self.persist_project_off_lock(entry.clone()).await;
                DaemonResponse::ProjectRegistered { project: entry }
            }
            DaemonRequest::ListTasks { project_root } => match self.list_tasks(project_root).await {
                Ok(tasks) => DaemonResponse::TaskList { tasks },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::GetTask { task_id } => match self.get_task_detail(&task_id).await {
                Ok(resp) => resp,
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::StartTask(params) => match self.start_task(params).await {
                Ok(task) => DaemonResponse::TaskStarted { task },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::SendPrompt {
                task_id,
                prompt,
                attachments,
            } => {
                match self.send_prompt(&task_id, &prompt, attachments).await {
                    Ok(()) => DaemonResponse::Ok {
                        message: Some("prompt dispatched".to_string()),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::SendRawPty { task_id, bytes } => {
                match self.send_raw_pty(&task_id, &bytes).await {
                    Ok(()) => DaemonResponse::Ok {
                        message: Some("raw pty input sent".to_string()),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::SendRawPtyBase64 { task_id, data_b64 } => {
                use base64::Engine as _;
                match base64::engine::general_purpose::STANDARD.decode(&data_b64) {
                    Ok(bytes) => match self.send_raw_pty(&task_id, &bytes).await {
                        Ok(()) => DaemonResponse::Ok {
                            message: Some("raw pty input sent".to_string()),
                        },
                        Err(err) => DaemonResponse::Error {
                            message: format!("{err:#}"),
                        },
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("invalid base64 pty payload: {err}"),
                    },
                }
            }
            DaemonRequest::RespondPermission {
                task_id,
                request_id,
                decision,
            } => match self.respond_permission(&task_id, &request_id, decision).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some("permission decision delivered".to_string()),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::ListPendingPermissions { task_id } => {
                let guard = self.pending_permissions.read().await;
                let permissions = match task_id {
                    Some(tid) => guard.get(&tid).cloned().unwrap_or_default(),
                    None => guard.values().flatten().cloned().collect(),
                };
                DaemonResponse::PendingPermissions { permissions }
            }
            DaemonRequest::SaveAnnotations {
                task_id,
                annotations,
            } => match self.save_annotations(&task_id, annotations).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some("annotations saved".to_string()),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::CreateThread { task_id, title } => {
                match self.create_thread(&task_id, title).await {
                    Ok(thread) => DaemonResponse::ThreadCreated { task_id, thread },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::StopTask { task_id } => match self.stop_task(&task_id).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some(format!("task '{task_id}' stopped")),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::CancelTask { task_id } => match self.cancel_task(&task_id).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some(format!("task '{task_id}' turn cancelled")),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::SetModel { task_id, model_id } => {
                match self.set_task_model(&task_id, &model_id).await {
                    Ok(()) => DaemonResponse::Ok {
                        message: Some(format!("switched model to '{model_id}'")),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::SetMode { task_id, mode_id } => {
                match self.set_task_mode(&task_id, &mode_id).await {
                    Ok(()) => DaemonResponse::Ok {
                        message: Some(format!("switched mode to '{mode_id}'")),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::CompactContext { task_id } => {
                match self.compact_task_context(&task_id).await {
                    Ok(summary) => DaemonResponse::Ok { message: summary },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::DeleteTask { task_id } => match self.delete_task(&task_id).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some(format!("task '{task_id}' deleted")),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::SetPrUrl { task_id, pr_url } => {
                match self.set_task_pr_url(&task_id, pr_url).await {
                    Ok(()) => DaemonResponse::Ok {
                        message: Some("PR URL saved".to_string()),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::ArchiveTask { task_id } => match self.archive_task(&task_id).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some(format!("task '{task_id}' archived")),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::GetTaskLogs {
                task_id,
                tail_lines,
            } => match self.get_task_logs(&task_id, tail_lines).await {
                Ok(resp) => resp,
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::GetTaskDiff { task_id } => match self.get_task_diff(&task_id).await {
                Ok(summary) => DaemonResponse::TaskDiff { task_id, summary },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::MergeTask(params) => match self.merge_task(params).await {
                Ok((task_id, merged_sha, target_branch)) => DaemonResponse::TaskMerged {
                    task_id,
                    merged_sha,
                    target_branch,
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::RewindCheckpoint {
                task_id,
                checkpoint_id,
            } => match self.rewind_checkpoint(&task_id, &checkpoint_id).await {
                Ok(()) => DaemonResponse::Ok {
                    message: Some(format!("rewound task '{task_id}' to checkpoint '{checkpoint_id}'")),
                },
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            },
            DaemonRequest::RunVerification { task_id } => {
                match self.run_verification(&task_id).await {
                    Ok(summary) => DaemonResponse::VerificationResult { task_id, summary },
                    Err(err) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                }
            }
            DaemonRequest::ListSchedules => {
                let db = Arc::clone(&self.db);
                match tokio::task::spawn_blocking(move || db.load_schedules()).await {
                    Ok(Ok(schedules)) => DaemonResponse::ScheduleList { schedules },
                    Ok(Err(err)) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("schedule query panicked: {err}"),
                    },
                }
            }
            DaemonRequest::UpsertSchedule { mut schedule } => {
                if schedule.id.trim().is_empty() {
                    schedule.id = format!("sched-{}", unix_secs());
                }
                if schedule.next_run_unix == 0 {
                    schedule.next_run_unix =
                        scheduler::compute_next_run_unix(&schedule, scheduler::now_unix_secs());
                }
                let db = Arc::clone(&self.db);
                let res = tokio::task::spawn_blocking(move || {
                    db.upsert_schedule(&schedule)?;
                    db.load_schedules()
                })
                .await;
                match res {
                    Ok(Ok(schedules)) => DaemonResponse::ScheduleList { schedules },
                    Ok(Err(err)) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("schedule upsert panicked: {err}"),
                    },
                }
            }
            DaemonRequest::DeleteSchedule { schedule_id } => {
                let db = Arc::clone(&self.db);
                let res = tokio::task::spawn_blocking(move || {
                    db.delete_schedule(&schedule_id)?;
                    db.load_schedules()
                })
                .await;
                match res {
                    Ok(Ok(schedules)) => DaemonResponse::ScheduleList { schedules },
                    Ok(Err(err)) => DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                    Err(err) => DaemonResponse::Error {
                        message: format!("schedule delete panicked: {err}"),
                    },
                }
            }
            DaemonRequest::SubscribeEvents { .. } => DaemonResponse::Subscribed,
        }
    }

    async fn get_task_detail(&self, task_id: &str) -> Result<DaemonResponse> {
        let task = {
            let state = self.state.read().await;
            let (_, t) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            t.clone()
        };
        let live_status = self.sessions.read().await.get(task_id).map(|h| h.status());
        let pending_permissions = self
            .pending_permissions
            .read()
            .await
            .get(task_id)
            .cloned()
            .unwrap_or_default();
        Ok(DaemonResponse::TaskDetail {
            task: Box::new(task),
            live_status,
            pending_permissions,
        })
    }

    async fn save_annotations(
        &self,
        task_id: &str,
        annotations: Vec<ReviewAnnotation>,
    ) -> Result<()> {
        let (task_clone, project_name, live_status) = {
            let mut state = self.state.write().await;
            let project_id = state
                .task_project_index
                .get(task_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let project_name = state
                .projects
                .get(&project_id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| project_id.clone());
            let store = state
                .stores
                .get_mut(&project_id)
                .ok_or_else(|| anyhow::anyhow!("missing store for project '{project_id}'"))?;
            let task = store
                .find_task_mut(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            task.review_annotations = annotations;
            task.updated_at_unix = unix_secs();
            let live = self.sessions.read().await.get(task_id).map(|h| h.status());
            (task.clone(), project_name, live)
        };
        self.persist_task_off_lock(task_clone.clone()).await;
        let summary = self
            .summarize_task(&task_clone, &project_name, live_status)
            .await;
        self.emit_daemon_event(DaemonEvent::task_updated(summary));
        Ok(())
    }

    async fn create_thread(
        &self,
        task_id: &str,
        title: Option<String>,
    ) -> Result<AgentThreadRecord> {
        let now = unix_secs();
        let (thread, task_clone) = {
            let mut state = self.state.write().await;
            let (_, task) = state
                .get_task_mut(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let idx = task.threads.len() + 1;
            let thread_id = format!("th-{}-{idx}", task.id);
            let thread = AgentThreadRecord {
                id: thread_id.clone(),
                title: title
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Thread {idx}")),
                mode: AgentThreadMode::Chat,
                session_log_id: Some(thread_id),
                external_session_id: None,
                messages: Vec::new(),
                created_at_unix: now,
                updated_at_unix: now,
            };
            task.threads.push(thread.clone());
            task.updated_at_unix = now;
            (thread, task.clone())
        };
        self.persist_task_off_lock(task_clone).await;
        Ok(thread)
    }

    async fn rewind_checkpoint(&self, task_id: &str, checkpoint_id: &str) -> Result<()> {
        let (working_dir, tree_sha, cp_created, cp_label) = {
            let state = self.state.read().await;
            let (_, task) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let cp = task
                .checkpoints
                .iter()
                .find(|c| c.id == checkpoint_id)
                .ok_or_else(|| anyhow::anyhow!("unknown checkpoint '{checkpoint_id}'"))?;
            (
                task.working_dir().to_path_buf(),
                cp.tree_sha.clone(),
                cp.created_at_unix,
                cp.label.clone(),
            )
        };
        tokio::task::spawn_blocking(move || tylos_git::restore_checkpoint(&working_dir, &tree_sha))
            .await
            .context("rewind_checkpoint panicked")??;

        // Keep persisted chat history consistent with the rewound file state by trimming
        // messages created after the checkpoint and recording a clear rewind marker.
        let now = unix_secs();
        let task_snap = {
            let mut state = self.state.write().await;
            if let Some(pid) = state.task_project_index.get(task_id).cloned() {
                let pname = state
                    .projects
                    .get(&pid)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| pid.clone());
                let live = self.sessions.read().await.get(task_id).map(|h| h.status());
                state.stores.get_mut(&pid).and_then(|s| {
                    s.find_task_mut(task_id).map(|t| {
                        if let Some(thread) = t.threads.first_mut() {
                            if cp_created > 0 {
                                thread.messages.retain(|m| m.timestamp_unix <= cp_created);
                            }
                            thread.messages.push(PersistedMessage {
                                id: format!("rewind-{now}"),
                                role: PersistedMessageRole::System,
                                content: format!(
                                    "[Rewound workspace files and conversation history to checkpoint '{cp_label}']"
                                ),
                                thinking: None,
                                tool_calls: Vec::new(),
                                attachments: Vec::new(),
                                timestamp_unix: now,
                            });
                            thread.updated_at_unix = now;
                        }
                        t.checkpoints.retain(|c| c.created_at_unix <= cp_created);
                        t.updated_at_unix = now;
                        (t.clone(), pname, live)
                    })
                })
            } else {
                None
            }
        };
        if let Some((t, pname, live)) = task_snap {
            self.persist_task_off_lock(t.clone()).await;
            let ts = self.summarize_task(&t, &pname, live).await;
            self.emit_daemon_event(DaemonEvent::task_updated(ts));
        }
        Ok(())
    }

    async fn run_verification(&self, task_id: &str) -> Result<VerificationSummary> {
        let (working_dir, repo_root) = {
            let state = self.state.read().await;
            let (_, task) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            (task.working_dir().to_path_buf(), task.repo_root.clone())
        };

        let commands = tokio::task::spawn_blocking(move || {
            let cfg = ProjectConfig::load_for_project(&repo_root).unwrap_or_default();
            if !cfg.verification_commands.is_empty() {
                cfg.verification_commands
            } else if working_dir.join("Cargo.toml").is_file() {
                vec!["cargo test --no-fail-fast".to_string()]
            } else if working_dir.join("package.json").is_file() {
                vec!["npm test".to_string()]
            } else {
                Vec::new()
            }
        })
        .await
        .unwrap_or_default();

        if commands.is_empty() {
            bail!("no verification_commands configured in .tylos/project.toml and no default test runner detected");
        }

        let cmd_str = commands.join(" && ");
        let wd = {
            let state = self.state.read().await;
            state
                .get_task(task_id)
                .map(|(_, t)| t.working_dir().to_path_buf())
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?
        };
        let cmd_for_exec = cmd_str.clone();
        let (passed, output_tail) = tokio::task::spawn_blocking(move || -> (bool, String) {
            #[cfg(windows)]
            let mut cmd = {
                let mut c = Command::new("cmd.exe");
                c.args(["/C", &cmd_for_exec]).creation_flags(CREATE_NO_WINDOW);
                c
            };
            #[cfg(not(windows))]
            let mut cmd = {
                let mut c = Command::new("sh");
                c.args(["-c", &cmd_for_exec]);
                c
            };
            cmd.current_dir(&wd);
            match cmd.output() {
                Ok(out) => {
                    let combined = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let tail: String = combined
                        .lines()
                        .rev()
                        .take(25)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("\n");
                    (out.status.success(), tail)
                }
                Err(err) => (false, format!("failed to spawn verification command: {err}")),
            }
        })
        .await
        .context("verification runner panicked")?;

        let summary = VerificationSummary {
            passed,
            command: cmd_str,
            summary: output_tail,
            ran_at_unix: unix_secs(),
        };

        let task_snap = {
            let mut state = self.state.write().await;
            let project_id = state.task_project_index.get(task_id).cloned();
            if let Some(pid) = project_id {
                let pname = state
                    .projects
                    .get(&pid)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| pid.clone());
                let live = self.sessions.read().await.get(task_id).map(|h| h.status());
                state.stores.get_mut(&pid).and_then(|s| {
                    s.find_task_mut(task_id).map(|t| {
                        t.verification = Some(summary.clone());
                        t.updated_at_unix = unix_secs();
                        (t.clone(), pname, live)
                    })
                })
            } else {
                None
            }
        };
        if let Some((t, pname, live)) = task_snap {
            self.persist_task_off_lock(t.clone()).await;
            let ts = self.summarize_task(&t, &pname, live).await;
            self.emit_daemon_event(DaemonEvent::task_updated(ts));
        }
        Ok(summary)
    }

    /// Stops all live sessions, transitions active tasks to `Exited`, and flushes
    /// task stores to SQLite WAL before signaling the server accept loop to terminate.
    pub async fn prepare_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.emit_daemon_event(DaemonEvent::DaemonStopping);
        let handles: Vec<Arc<dyn AgentSessionHandle>> = {
            let mut guard = self.sessions.write().await;
            guard.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            let _ = handle.stop().await;
        }
        // Wait for any in-flight event forwarder / diff refresh persistence to finish
        // before transitioning active tasks to Exited and flushing to SQLite WAL.
        let _gate = self.forwarder_gate.lock().await;
        self.pending_permissions.write().await.clear();

        let now = unix_secs();
        let mut modified_tasks = Vec::new();
        {
            let mut state = self.state.write().await;
            for store in state.stores.values_mut() {
                for task in &mut store.tasks {
                    if matches!(
                        task.status,
                        PersistedTaskStatus::Running | PersistedTaskStatus::WaitingForInput
                    ) {
                        task.status = PersistedTaskStatus::Exited;
                        task.status_note =
                            Some("Stopped cleanly during daemon shutdown".to_string());
                        task.updated_at_unix = now;
                        modified_tasks.push(task.clone());
                    }
                }
            }
        }
        for task in modified_tasks {
            self.persist_task_off_lock(task).await;
        }
    }

    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub async fn shutdown_all(&self) {
        self.prepare_shutdown().await;
        self.signal_shutdown();
    }

    async fn list_tasks(&self, project_root: Option<PathBuf>) -> Result<Vec<TaskSummary>> {
        let filter_canon = project_root.map(|p| dunce_canonicalize(&p));
        let state = self.state.read().await;
        let sessions = self.sessions.read().await;

        let mut out = Vec::new();
        for proj in &state.projects.projects {
            if let Some(target) = &filter_canon
                && dunce_canonicalize(&proj.root_path) != *target
            {
                continue;
            }
            if let Some(store) = state.stores.get(&proj.id) {
                for task in &store.tasks {
                    let live = sessions.get(&task.id).map(|h| h.status());
                    out.push(self.summarize_task(task, &proj.name, live).await);
                }
            }
        }
        out.sort_by(|a, b| b.updated_at_unix.cmp(&a.updated_at_unix));
        Ok(out)
    }

    async fn start_task(self: &Arc<Self>, params: StartTaskParams) -> Result<TaskSummary> {
        let canon_root = dunce_canonicalize(&params.project_root);
        if !canon_root.exists() {
            bail!("project root does not exist: {}", canon_root.display());
        }

        let (settings, registry) = self.build_registry();
        let project_cfg = ProjectConfig::load_for_project(&canon_root).unwrap_or_default();

        let profile_id = params
            .agent_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| project_cfg.preferred_agent_profile.clone())
            .unwrap_or_else(|| {
                if settings.default_agent_profile.trim().is_empty() {
                    "tylos-native".to_string()
                } else {
                    settings.default_agent_profile.clone()
                }
            });

        let profile = registry
            .get(&profile_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown agent profile '{profile_id}'"))?;

        let now = unix_secs();
        let ts_millis = unix_millis();
        let ts_b36 = base36_encode(ts_millis);
        let ts_short = if ts_b36.len() > 6 {
            &ts_b36[ts_b36.len() - 6..]
        } else {
            ts_b36.as_str()
        };
        let pid_b36 = base36_encode(u64::from(std::process::id()));

        let mut attempt = 0u32;
        let (task_id, thread_id, short_id) = loop {
            let seq = TASK_ID_SEQ.fetch_add(1, Ordering::Relaxed);
            let seq_b36 = base36_encode(seq);
            let candidate_task = format!("task-{ts_b36}-{pid_b36}-{seq_b36}");
            let candidate_thread = format!("th-{ts_b36}-{pid_b36}-{seq_b36}");
            let candidate_short = format!("t{ts_short}{seq_b36}");

            let id_taken = {
                let state = self.state.read().await;
                state.task_project_index.contains_key(&candidate_task)
            };
            let dir_taken = if params.use_worktree {
                let candidate_dir = match settings.worktree_root_mode {
                    WorktreeRootMode::AppDataShort => {
                        default_worktree_path(&canon_root, &candidate_short)
                    }
                    WorktreeRootMode::RepoLocalDotTylos => {
                        local_worktree_path(&canon_root, &candidate_short)
                    }
                };
                candidate_dir.exists()
            } else {
                false
            };

            if (!id_taken && !dir_taken) || attempt >= 64 {
                break (candidate_task, candidate_thread, candidate_short);
            }
            attempt += 1;
        };

        let workspace_kind = if params.use_worktree {
            let base_branch = params
                .base_branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| project_cfg.default_base_branch.clone())
                .or_else(|| current_git_branch(&canon_root))
                .unwrap_or_else(|| "main".to_string());

            let setup = WorktreeSetupOptions {
                copy_env_files: project_cfg.worktree_setup.copy_env_files,
                junction_heavy_dirs: project_cfg.worktree_setup.junction_heavy_dirs,
                heavy_dir_names: project_cfg.worktree_setup.heavy_dir_names.clone(),
                custom_hook_cmd: project_cfg.worktree_setup.setup_command.clone(),
            };
            let target_dir = match settings.worktree_root_mode {
                WorktreeRootMode::AppDataShort => default_worktree_path(&canon_root, &short_id),
                WorktreeRootMode::RepoLocalDotTylos => local_worktree_path(&canon_root, &short_id),
            };
            let branch_name = format!("agent/{task_id}");
            let root_clone = canon_root.clone();
            let branch_clone = branch_name.clone();
            let base_clone = base_branch.clone();
            let dir_clone = target_dir.clone();
            let wt_info = tokio::task::spawn_blocking(move || {
                create_worktree(
                    &root_clone,
                    &branch_clone,
                    Some(&base_clone),
                    Some(&dir_clone),
                    &setup,
                )
            })
            .await
            .context("create_worktree task panicked")??;

            TaskWorkspaceKind::Worktree {
                worktree_path: wt_info.path,
                branch: branch_name,
                base_branch,
            }
        } else {
            TaskWorkspaceKind::CurrentTree
        };

        let effective_workspace_roots = if !params.workspace_roots.is_empty() {
            params.workspace_roots.clone()
        } else {
            vec![canon_root.clone()]
        };
        let working_dir = match workspace_kind.worktree_path() {
            Some(wt) => wt.to_path_buf(),
            None if effective_workspace_roots.len() > 1 => {
                tylos_workspace::common_workspace_ancestor(&effective_workspace_roots)
                    .or_else(|| {
                        params
                            .workspace_file
                            .as_deref()
                            .and_then(Path::parent)
                            .filter(|p| p.is_dir())
                            .map(dunce_canonicalize)
                    })
                    .unwrap_or_else(|| canon_root.clone())
            }
            None => canon_root.clone(),
        };

        let mcp_servers = Self::merge_mcp_servers(&settings.mcp_servers, &project_cfg.mcp_servers);

        let cp_root_start = working_dir.clone();
        let cp_extra_start = if workspace_kind.worktree_path().is_some() {
            Vec::new()
        } else {
            effective_workspace_roots.clone()
        };

        let mut ctx = AgentSessionContext::new(
            task_id.clone(),
            thread_id.clone(),
            working_dir,
            profile.clone(),
            self.event_bus.clone(),
        );
        // Keep isolated worktree sessions strictly confined to their own worktree directory;
        // only expose sibling workspace roots in Local (CurrentTree) mode!
        ctx.workspace_roots = if workspace_kind.worktree_path().is_some() {
            Vec::new()
        } else {
            effective_workspace_roots.clone()
        };
        ctx.workspace_name = params
            .workspace_file
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(String::from);
        ctx.mcp_servers = mcp_servers;
        ctx.active_file = params.active_file.clone();
        tylos_ai::set_default_reasoning_effort(&settings.reasoning_effort);
        ctx.model_override = params
            .model_id
            .clone()
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
                settings
                    .selected_model_for_profile(&profile.id)
                    .map(String::from)
            });
        let mut eff_policy = settings.permission_policy.clone();
        if params.tags.iter().any(|t| t == "scheduled")
            && eff_policy.mode == tylos_workspace::PermissionPolicyMode::RequestReview
        {
            // Headless scheduled automations cannot answer interactive permission modals;
            // keep all built-in dangerous command denylists & protected file blocks enforced.
            eff_policy.mode = tylos_workspace::PermissionPolicyMode::AlwaysProceed;
        }
        ctx.permission_policy = eff_policy;
        if settings.lsp_enabled {
            ctx.lsp_manager = Some(Arc::clone(&self.lsp_manager));
            ctx.diagnostics_cache = Some(Arc::clone(&self.diagnostics_cache));
        }
        if self.config.log_dir_override.is_some() {
            ctx.log_path_override = Some(self.config.session_log_file(&thread_id));
        }

        let handle = match start_agent_session(ctx).await {
            Ok(h) => h,
            Err(err) => {
                if let TaskWorkspaceKind::Worktree {
                    worktree_path,
                    branch,
                    ..
                } = &workspace_kind
                {
                    let r = canon_root.clone();
                    let w = worktree_path.clone();
                    let b = branch.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = remove_worktree(&r, &w, true, Some(&b));
                        let _ = prune_worktrees(&r);
                    })
                    .await;
                }
                return Err(err);
            }
        };

        if let Some(ref mode_id) = params.initial_mode
            && !mode_id.trim().is_empty()
        {
            let _ = handle.set_mode(mode_id).await;
        }

        let trimmed_prompt = params.prompt.trim().to_string();
        let start_attachments = params.attachments;
        let title = derive_task_title(&trimmed_prompt, params.title.as_deref());
        let initial_messages = if trimmed_prompt.is_empty() && start_attachments.is_empty() {
            Vec::new()
        } else {
            vec![PersistedMessage {
                id: format!("msg-{now}-1"),
                role: PersistedMessageRole::User,
                content: trimmed_prompt.clone(),
                thinking: None,
                tool_calls: Vec::new(),
                attachments: start_attachments.clone(),
                timestamp_unix: now,
            }]
        };
        let thread_mode = if profile.tier == AgentTier::ManagedPty {
            AgentThreadMode::Pty
        } else {
            AgentThreadMode::Chat
        };
        let ext_session_id = handle.external_session_id();

        let summary = {
            // Serialize state insertion + SQLite persistence with `run_event_forwarder` and
            // `prepare_shutdown` so an earlier `Running` snapshot can never overwrite a newer
            // `Idle` / `Exited` status persisted by the event forwarder.
            let _gate = self.forwarder_gate.lock().await;
            let (summary, proj_entry_clone, record_clone) = {
                let mut state = self.state.write().await;
                let proj_entry = state
                    .projects
                    .register_or_touch_workspace(
                        canon_root.clone(),
                        None,
                        params.workspace_file.clone(),
                        effective_workspace_roots.clone(),
                    )
                    .clone();

                let project_id = proj_entry.id.clone();
                let project_name = proj_entry.name.clone();
                let store = state
                    .stores
                    .entry(project_id.clone())
                    .or_insert_with(|| AgentTaskStore {
                        project_id: project_id.clone(),
                        tasks: Vec::new(),
                    });

                let record = AgentTaskRecord {
                    id: task_id.clone(),
                    project_id: project_id.clone(),
                    repo_root: canon_root,
                    title,
                    prompt: trimmed_prompt.clone(),
                    agent_profile_id: profile.id.clone(),
                    workspace_kind,
                    status: if trimmed_prompt.is_empty() && start_attachments.is_empty() {
                        PersistedTaskStatus::Idle
                    } else {
                        PersistedTaskStatus::Running
                    },
                    status_note: None,
                    fan_out_group_id: params.fan_out_group_id,
                    parent_task_id: params.parent_task_id,
                    tags: params.tags,
                    threads: vec![AgentThreadRecord {
                        id: thread_id.clone(),
                        title: "Main thread".to_string(),
                        mode: thread_mode,
                        session_log_id: Some(thread_id.clone()),
                        external_session_id: ext_session_id,
                        messages: initial_messages,
                        created_at_unix: now,
                        updated_at_unix: now,
                    }],
                    review_annotations: Vec::new(),
                    diff_additions: 0,
                    diff_deletions: 0,
                    created_at_unix: now,
                    updated_at_unix: now,
                    ..Default::default()
                };

                store.upsert_task(record.clone());
                state
                    .task_project_index
                    .insert(task_id.clone(), project_id.clone());
                let summary = self
                    .summarize_task(&record, &project_name, Some(handle.status()))
                    .await;
                (summary, proj_entry, record)
            };

            self.persist_project_off_lock(proj_entry_clone).await;
            self.persist_task_off_lock(record_clone).await;
            summary
        };

        self.sessions
            .write()
            .await
            .insert(task_id.clone(), Arc::clone(&handle));

        self.emit_daemon_event(DaemonEvent::task_updated(summary.clone()));

        if !trimmed_prompt.is_empty() || !start_attachments.is_empty() {
            let mgr = Arc::clone(self);
            let tid = task_id.clone();
            let thid = thread_id.clone();
            let prompt_owned = trimmed_prompt;
            let cp_root = cp_root_start;
            let cp_extra = cp_extra_start;
            tokio::spawn(async move {
                let lock = mgr.prompt_lock_for(&tid).await;
                let _guard = lock.lock().await;
                if handle.tier() != tylos_agent::AgentTier::NativeAi {
                    let _ = tylos_agent::capture_pre_turn_checkpoint(
                        cp_root,
                        cp_extra,
                        tid.clone(),
                        thid.clone(),
                        1,
                        &prompt_owned,
                        &mgr.event_bus,
                    )
                    .await;
                }
                if let Err(err) = handle
                    .send_prompt_with_attachments(&prompt_owned, &start_attachments)
                    .await
                {
                    mgr.event_bus.emit(AgentEvent::Error {
                        task_id: tid.clone(),
                        thread_id: thid.clone(),
                        message: format!("{err:#}"),
                    });
                    mgr.event_bus
                        .set_status(tid, thid, AgentStatus::Failed, Some(format!("{err:#}")))
                        .await;
                }
            });
        }

        Ok(summary)
    }

    async fn send_prompt(
        self: &Arc<Self>,
        task_id: &str,
        prompt: &str,
        attachments: Vec<tylos_workspace::PersistedAttachment>,
    ) -> Result<()> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() && attachments.is_empty() {
            bail!("prompt cannot be empty");
        }

        let handle = {
            let existing = self.sessions.read().await.get(task_id).cloned();
            match existing {
                Some(h) if !matches!(h.status(), AgentStatus::Exited | AgentStatus::Failed) => h,
                _ => {
                    let rlock = self.respawn_lock_for(task_id).await;
                    let _rguard = rlock.lock().await;
                    let recheck = self.sessions.read().await.get(task_id).cloned();
                    match recheck {
                        Some(h)
                            if !matches!(h.status(), AgentStatus::Exited | AgentStatus::Failed) =>
                        {
                            h
                        }
                        _ => self.respawn_task_session(task_id).await?,
                    }
                }
            }
        };

        {
            let _gate = self.forwarder_gate.lock().await;
            let task_to_persist = {
                let now = unix_secs();
                let mut state = self.state.write().await;
                let ext_sid = handle.external_session_id();
                if let Some((_, task)) = state.get_task_mut(task_id) {
                    let th_id = handle.thread_id().to_string();
                    if let Some(thread) = task.threads.iter_mut().find(|t| t.id == th_id) {
                        if ext_sid.is_some() {
                            thread.external_session_id = ext_sid;
                        }
                        thread.messages.push(PersistedMessage {
                            id: format!("msg-{now}-{}", thread.messages.len() + 1),
                            role: PersistedMessageRole::User,
                            content: trimmed.to_string(),
                            thinking: None,
                            tool_calls: Vec::new(),
                            attachments: attachments.clone(),
                            timestamp_unix: now,
                        });
                        thread.updated_at_unix = now;
                    }
                    task.status = PersistedTaskStatus::Running;
                    task.updated_at_unix = now;
                    Some(task.clone())
                } else {
                    None
                }
            };
            if let Some(task) = task_to_persist {
                self.persist_task_off_lock(task).await;
            }
        }

        let (cp_root, cp_extra, next_turn_no) = {
            let state = self.state.read().await;
            if let Some((proj_id, task)) = state.get_task(task_id) {
                let proj_opt = state.projects.get(proj_id);
                let root = task
                    .workspace_kind
                    .worktree_path()
                    .map(Path::to_path_buf)
                    .or_else(|| proj_opt.map(|p| p.local_working_dir()))
                    .unwrap_or_else(|| task.working_dir().to_path_buf());
                let extra = if task.workspace_kind.worktree_path().is_some() {
                    Vec::new()
                } else {
                    proj_opt.map(|p| p.effective_roots()).unwrap_or_default()
                };
                (Some(root), extra, (task.checkpoints.len() as u32).saturating_add(1))
            } else {
                (None, Vec::new(), 1)
            }
        };

        let mgr = Arc::clone(self);
        let tid = task_id.to_string();
        let thid = handle.thread_id().to_string();
        let prompt_owned = trimmed.to_string();
        tokio::spawn(async move {
            let lock = mgr.prompt_lock_for(&tid).await;
            let _guard = lock.lock().await;
            if handle.tier() != tylos_agent::AgentTier::NativeAi
                && let Some(root) = cp_root
            {
                let _ = tylos_agent::capture_pre_turn_checkpoint(
                    root,
                    cp_extra,
                    tid.clone(),
                    thid.clone(),
                    next_turn_no,
                    &prompt_owned,
                    &mgr.event_bus,
                )
                .await;
            }
            if let Err(err) = handle
                .send_prompt_with_attachments(&prompt_owned, &attachments)
                .await
            {
                mgr.event_bus.emit(AgentEvent::Error {
                    task_id: tid.clone(),
                    thread_id: thid.clone(),
                    message: format!("{err:#}"),
                });
                mgr.event_bus
                    .set_status(tid, thid, AgentStatus::Failed, Some(format!("{err:#}")))
                    .await;
            }
        });

        Ok(())
    }

    async fn respawn_task_session(&self, task_id: &str) -> Result<Arc<dyn AgentSessionHandle>> {
        let (task, proj_entry) = {
            let state = self.state.read().await;
            let (pid, task) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let proj = state.projects.get(pid).cloned();
            (task.clone(), proj)
        };

        let repo_root = task.repo_root.clone();
        let project_cfg = tokio::task::spawn_blocking(move || {
            ProjectConfig::load_for_project(&repo_root).unwrap_or_default()
        })
        .await
        .unwrap_or_default();

        let (settings, registry) = self.build_registry();
        let mcp_servers = Self::merge_mcp_servers(&settings.mcp_servers, &project_cfg.mcp_servers);
        let profile = registry
            .get(&task.agent_profile_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown agent profile '{}'", task.agent_profile_id))?;

        let thread_id = task
            .threads
            .last()
            .map(|t| t.id.clone())
            .unwrap_or_else(|| format!("th-{}", task.id));

        let working_dir = match task.workspace_kind.worktree_path() {
            Some(wt) => wt.to_path_buf(),
            None => proj_entry
                .as_ref()
                .map(|p| p.local_working_dir())
                .unwrap_or_else(|| task.working_dir().to_path_buf()),
        };

        let mut ctx = AgentSessionContext::new(
            task.id.clone(),
            thread_id.clone(),
            working_dir,
            profile,
            self.event_bus.clone(),
        );
        if let Some(ref proj) = proj_entry {
            if task.workspace_kind.worktree_path().is_none() {
                ctx.workspace_roots = proj.effective_roots();
            }
            ctx.workspace_name = Some(proj.name.clone());
        }
        ctx.initial_checkpoint_count = task.checkpoints.len();
        if let Some(last_thread) = task.threads.last() {
            let mut hydrated = Vec::with_capacity(last_thread.messages.len() + 1);
            if let Some(handoff) =
                build_artifacts_and_plan_handoff_message(&task.plan_steps, &task.artifacts, 12_000)
            {
                hydrated.push(handoff);
            }
            hydrated.extend(last_thread.messages.iter().cloned());
            ctx.initial_history = hydrated;
            ctx.resume_session_id = last_thread.external_session_id.clone();
        }
        ctx.model_override = settings
            .selected_model_for_profile(&task.agent_profile_id)
            .map(String::from);
        ctx.mcp_servers = mcp_servers;
        let mut eff_policy = settings.permission_policy.clone();
        if task.tags.iter().any(|t| t == "scheduled")
            && eff_policy.mode == tylos_workspace::PermissionPolicyMode::RequestReview
        {
            // Headless scheduled automations cannot answer interactive permission modals;
            // keep all built-in dangerous command denylists & protected file blocks enforced.
            eff_policy.mode = tylos_workspace::PermissionPolicyMode::AlwaysProceed;
        }
        ctx.permission_policy = eff_policy;
        if settings.lsp_enabled {
            ctx.lsp_manager = Some(Arc::clone(&self.lsp_manager));
            ctx.diagnostics_cache = Some(Arc::clone(&self.diagnostics_cache));
        }
        if self.config.log_dir_override.is_some() {
            ctx.log_path_override = Some(self.config.session_log_file(&thread_id));
        }

        let handle = start_agent_session(ctx).await?;
        self.sessions
            .write()
            .await
            .insert(task.id.clone(), Arc::clone(&handle));
        Ok(handle)
    }

    async fn send_raw_pty(&self, task_id: &str, bytes: &[u8]) -> Result<()> {
        let handle = self
            .sessions
            .read()
            .await
            .get(task_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("task '{task_id}' is not currently running"))?;
        handle.send_raw_pty(bytes).await
    }

    async fn respond_permission(
        &self,
        task_id: &str,
        request_id: &str,
        decision: PermissionDecision,
    ) -> Result<()> {
        let handle = self
            .sessions
            .read()
            .await
            .get(task_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("task '{task_id}' is not currently running"))?;
        handle.respond_permission(request_id, decision).await?;
        let mut perms = self.pending_permissions.write().await;
        if let Some(list) = perms.get_mut(task_id) {
            list.retain(|p| p.request_id != request_id);
            if list.is_empty() {
                perms.remove(task_id);
            }
        }
        Ok(())
    }

    async fn stop_task(&self, task_id: &str) -> Result<()> {
        let handle = self.sessions.write().await.remove(task_id);
        if let Some(h) = handle {
            let _ = h.stop().await;
        }
        self.pending_permissions.write().await.remove(task_id);

        let (task_clone, updated_summary) = {
            let mut state = self.state.write().await;
            if let Some(project_id) = state.task_project_index.get(task_id).cloned() {
                let project_name = state
                    .projects
                    .get(&project_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| project_id.clone());
                let store = state
                    .stores
                    .get_mut(&project_id)
                    .ok_or_else(|| anyhow::anyhow!("missing store for project '{project_id}'"))?;
                let task = store
                    .find_task_mut(task_id)
                    .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
                task.status = PersistedTaskStatus::Exited;
                task.status_note = Some("Stopped via daemon".to_string());
                task.updated_at_unix = unix_secs();
                let tc = task.clone();
                let summary = self
                    .summarize_task(&tc, &project_name, Some(AgentStatus::Exited))
                    .await;
                (tc, summary)
            } else {
                bail!("unknown task '{task_id}'");
            }
        };

        self.persist_task_off_lock(task_clone).await;
        self.emit_daemon_event(DaemonEvent::task_updated(updated_summary));
        Ok(())
    }

    async fn cancel_task(&self, task_id: &str) -> Result<()> {
        if let Some(handle) = self.sessions.read().await.get(task_id).cloned() {
            handle.cancel().await?;
        }
        self.pending_permissions.write().await.remove(task_id);
        Ok(())
    }

    async fn set_task_model(&self, task_id: &str, model_id: &str) -> Result<()> {
        if let Some(handle) = self.sessions.read().await.get(task_id).cloned() {
            handle.set_model(model_id).await?;
        }
        Ok(())
    }

    async fn set_task_mode(&self, task_id: &str, mode_id: &str) -> Result<()> {
        if let Some(handle) = self.sessions.read().await.get(task_id).cloned() {
            handle.set_mode(mode_id).await?;
        }
        Ok(())
    }

    async fn compact_task_context(&self, task_id: &str) -> Result<Option<String>> {
        let Some(handle) = self.sessions.read().await.get(task_id).cloned() else {
            return Ok(None);
        };
        handle.compact_context().await
    }

    async fn delete_task(&self, task_id: &str) -> Result<()> {
        if let Some(handle) = self.sessions.write().await.remove(task_id) {
            let _ = handle.stop().await;
        }
        self.pending_permissions.write().await.remove(task_id);
        {
            let mut state = self.state.write().await;
            if let Some(pid) = state.task_project_index.remove(task_id)
                && let Some(store) = state.stores.get_mut(&pid)
            {
                store.remove_task(task_id);
            }
        }
        let db = Arc::clone(&self.db);
        let tid = task_id.to_string();
        tokio::task::spawn_blocking(move || db.delete_task(&tid))
            .await
            .context("delete_task panicked")??;
        Ok(())
    }

    async fn set_task_pr_url(&self, task_id: &str, pr_url: String) -> Result<()> {
        let (task_clone, summary) = {
            let mut state = self.state.write().await;
            let pid = state
                .task_project_index
                .get(task_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let pname = state
                .projects
                .get(&pid)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| pid.clone());
            let store = state
                .stores
                .get_mut(&pid)
                .ok_or_else(|| anyhow::anyhow!("missing store for '{pid}'"))?;
            let task = store
                .find_task_mut(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            task.pr_url = Some(pr_url);
            task.updated_at_unix = unix_secs();
            let tc = task.clone();
            let sum = self.summarize_task(&tc, &pname, None).await;
            (tc, sum)
        };
        self.persist_task_off_lock(task_clone).await;
        self.emit_daemon_event(DaemonEvent::task_updated(summary));
        Ok(())
    }

    async fn archive_task(&self, task_id: &str) -> Result<()> {
        if let Some(handle) = self.sessions.write().await.remove(task_id) {
            let _ = handle.stop().await;
        }
        self.pending_permissions.write().await.remove(task_id);

        let worktree_to_remove = {
            let state = self.state.read().await;
            let (_, task) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            if let TaskWorkspaceKind::Worktree {
                worktree_path,
                branch,
                ..
            } = &task.workspace_kind
            {
                Some((
                    task.repo_root.clone(),
                    worktree_path.clone(),
                    branch.clone(),
                ))
            } else {
                None
            }
        };

        if let Some((repo_root, wt_path, branch)) = worktree_to_remove {
            tokio::task::spawn_blocking(move || -> Result<()> {
                if wt_path.exists() {
                    remove_worktree(&repo_root, &wt_path, true, Some(&branch))?;
                }
                let _ = prune_worktrees(&repo_root);
                Ok(())
            })
            .await
            .context("archive remove_worktree panicked")??;
        }

        let (task_clone, updated_summary) = {
            let mut state = self.state.write().await;
            let project_id = state
                .task_project_index
                .get(task_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let project_name = state
                .projects
                .get(&project_id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| project_id.clone());
            let store = state
                .stores
                .get_mut(&project_id)
                .ok_or_else(|| anyhow::anyhow!("missing store for project '{project_id}'"))?;
            let task = store
                .find_task_mut(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            task.status = PersistedTaskStatus::Archived;
            task.status_note = Some("Task archived".to_string());
            task.updated_at_unix = unix_secs();
            let tc = task.clone();
            let summary = self.summarize_task(&tc, &project_name, None).await;
            (tc, summary)
        };

        self.persist_task_off_lock(task_clone).await;
        self.emit_daemon_event(DaemonEvent::task_updated(updated_summary));
        Ok(())
    }

    async fn get_task_logs(&self, task_id: &str, tail_lines: usize) -> Result<DaemonResponse> {
        let (session_log_id, thread_messages) = {
            let state = self.state.read().await;
            let (_, task) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            let thread = task.threads.last();
            let log_id = thread.and_then(|t| t.session_log_id.clone());
            let msgs = thread.map(|t| t.messages.clone()).unwrap_or_default();
            (log_id, msgs)
        };

        let mut content = String::new();
        if let Some(ref log_id) = session_log_id {
            let path = self.config.session_log_file(log_id);
            if path.exists() {
                content = read_persisted_log_from(&path, tail_lines.max(1))?;
            }
        }

        if content.trim().is_empty() && !thread_messages.is_empty() {
            let mut rendered = Vec::new();
            for msg in &thread_messages {
                let role = match msg.role {
                    PersistedMessageRole::User => "USER",
                    PersistedMessageRole::Assistant => "ASSISTANT",
                    PersistedMessageRole::System => "SYSTEM",
                    PersistedMessageRole::Tool => "TOOL",
                };
                if let Some(thinking) = &msg.thinking
                    && !thinking.trim().is_empty()
                {
                    rendered.push(format!("[{role} thinking] {}", thinking.trim()));
                }
                for tc in &msg.tool_calls {
                    rendered.push(format!(
                        "[TOOL {} ({})] {}",
                        tc.name, tc.status, tc.arguments_json
                    ));
                }
                if !msg.content.trim().is_empty() {
                    rendered.push(format!("[{role}] {}", msg.content.trim_end()));
                }
            }
            let all_lines: Vec<String> = rendered
                .join("\n")
                .lines()
                .map(|l| l.to_string())
                .collect();
            let start = all_lines.len().saturating_sub(tail_lines.max(1));
            let sliced = all_lines[start..].to_vec();
            return Ok(DaemonResponse::TaskLogs {
                task_id: task_id.to_string(),
                session_log_id,
                content: sliced.join("\n"),
                lines: sliced,
            });
        }

        let lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
        Ok(DaemonResponse::TaskLogs {
            task_id: task_id.to_string(),
            session_log_id,
            content,
            lines,
        })
    }

    async fn get_task_diff(&self, task_id: &str) -> Result<WorktreeDiffSummary> {
        let (target_path, base_ref) = {
            let state = self.state.read().await;
            let (_, task) = state
                .get_task(task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{task_id}'"))?;
            match &task.workspace_kind {
                TaskWorkspaceKind::Worktree {
                    worktree_path,
                    base_branch,
                    ..
                } => (worktree_path.clone(), base_branch.clone()),
                TaskWorkspaceKind::CurrentTree => (task.repo_root.clone(), "HEAD".to_string()),
            }
        };

        let summary =
            tokio::task::spawn_blocking(move || diff_worktree_vs_base(&target_path, &base_ref))
                .await
                .context("diff_worktree_vs_base panicked")??;

        let task_to_persist = {
            let mut state = self.state.write().await;
            if let Some((_, task)) = state.get_task_mut(task_id) {
                task.diff_additions = summary.additions;
                task.diff_deletions = summary.deletions;
                task.updated_at_unix = unix_secs();
                Some(task.clone())
            } else {
                None
            }
        };
        if let Some(t) = task_to_persist {
            self.persist_task_off_lock(t).await;
        }

        Ok(summary)
    }

    async fn merge_task(&self, params: MergeTaskParams) -> Result<(String, String, String)> {
        if let Some(handle) = self.sessions.write().await.remove(&params.task_id) {
            let _ = handle.stop().await;
        }
        self.pending_permissions
            .write()
            .await
            .remove(&params.task_id);

        let (repo_root, worktree_path, worktree_branch, default_base) = {
            let state = self.state.read().await;
            let (_, task) = state
                .get_task(&params.task_id)
                .ok_or_else(|| anyhow::anyhow!("unknown task '{}'", params.task_id))?;
            match &task.workspace_kind {
                TaskWorkspaceKind::Worktree {
                    worktree_path,
                    branch,
                    base_branch,
                } => (
                    task.repo_root.clone(),
                    worktree_path.clone(),
                    branch.clone(),
                    base_branch.clone(),
                ),
                TaskWorkspaceKind::CurrentTree => {
                    bail!(
                        "task '{}' runs in CurrentTree mode and has no worktree branch to merge",
                        params.task_id
                    );
                }
            }
        };

        let target_branch = params
            .target_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(default_base);

        let task_id_c = params.task_id.clone();
        let root_c = repo_root.clone();
        let branch_c = worktree_branch.clone();
        let target_c = target_branch.clone();
        let strategy = params.strategy;
        let msg = params.commit_message.clone();
        let wt_c = worktree_path.clone();
        let remove_wt = params.remove_worktree;

        let merged_sha = tokio::task::spawn_blocking(move || -> Result<String> {
            let auto_commit_msg = msg
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Commit agent changes for {task_id_c}"));
            commit_dirty_worktree_if_needed(&wt_c, &auto_commit_msg)?;

            let sha = merge_worktree_branch(
                &root_c,
                &branch_c,
                &target_c,
                strategy,
                msg.as_deref(),
            )?;
            if remove_wt {
                remove_worktree(&root_c, &wt_c, true, Some(&branch_c))?;
                let _ = prune_worktrees(&root_c);
            }
            Ok(sha)
        })
        .await
        .context("merge_worktree_branch panicked")??;

        let (task_to_persist, updated_summary) = {
            let mut state = self.state.write().await;
            let mut result = (None, None);
            if let Some(project_id) = state.task_project_index.get(&params.task_id).cloned() {
                let project_name = state
                    .projects
                    .get(&project_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| project_id.clone());
                if let Some(store) = state.stores.get_mut(&project_id)
                    && let Some(task) = store.find_task_mut(&params.task_id)
                {
                    task.status = PersistedTaskStatus::Merged;
                    task.status_note =
                        Some(format!("Merged into {target_branch} ({merged_sha})"));
                    task.updated_at_unix = unix_secs();
                    let tc = task.clone();
                    let summary = self.summarize_task(&tc, &project_name, None).await;
                    result = (Some(tc), Some(summary));
                }
            }
            result
        };

        if let Some(tc) = task_to_persist {
            self.persist_task_off_lock(tc).await;
        }
        if let Some(summary) = updated_summary {
            self.emit_daemon_event(DaemonEvent::task_updated(summary));
        }

        Ok((params.task_id, merged_sha, target_branch))
    }
}

async fn handle_client(mut conn: IpcConnection, manager: Arc<AgentManager>) {
    loop {
        let req = match conn.recv_json::<DaemonRequest>().await {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(err) => {
                let _ = conn
                    .send_json(&DaemonResponse::Error {
                        message: format!("invalid request: {err:#}"),
                    })
                    .await;
                break;
            }
        };

        if let DaemonRequest::SubscribeEvents { task_id, since_seq } = req {
            // Subscribe to live stream BEFORE replaying journal so zero events fall through the gap.
            let mut rx = manager.subscribe_daemon_events();
            if conn.send_json(&DaemonResponse::Subscribed).await.is_err() {
                break;
            }

            let mut last_sent_seq = 0u64;
            if let Some(since) = since_seq {
                for (seq, ev) in manager.replay_since(since, task_id.as_deref()) {
                    last_sent_seq = last_sent_seq.max(seq);
                    let is_stopping = matches!(ev, DaemonEvent::DaemonStopping);
                    if conn.send_json(&ev).await.is_err() {
                        return;
                    }
                    if is_stopping {
                        return;
                    }
                }
            }
            // Send an immediate initial watermark heartbeat so clients track `last_seq` right away.
            let initial_seq = manager.journal.latest_seq().max(last_sent_seq);
            if conn
                .send_json(&DaemonEvent::Heartbeat { seq: initial_seq })
                .await
                .is_err()
            {
                return;
            }

            let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
            heartbeat.tick().await;
            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        let seq = manager.journal.latest_seq().max(last_sent_seq);
                        if conn.send_json(&DaemonEvent::Heartbeat { seq }).await.is_err() {
                            return;
                        }
                    }
                    recv = rx.recv() => {
                        match recv {
                            Ok((seq, ev)) => {
                                if seq <= last_sent_seq {
                                    continue;
                                }
                                if !event_matches_task(&ev, task_id.as_deref()) {
                                    continue;
                                }
                                last_sent_seq = seq;
                                let is_stopping = matches!(ev, DaemonEvent::DaemonStopping);
                                if conn.send_json(&ev).await.is_err() {
                                    return;
                                }
                                if is_stopping {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => return,
                        }
                    }
                }
            }
        }

        let is_shutdown = matches!(req, DaemonRequest::Shutdown);
        let resp = manager.handle_request(req).await;
        let send_res = conn.send_json(&resp).await;
        if is_shutdown {
            manager.signal_shutdown();
            break;
        }
        if send_res.is_err() {
            break;
        }
    }
}

/// Handle to a running `tylosd` server instance (used by `main.rs` and isolated tests).
pub struct RunningDaemon {
    endpoint: IpcEndpoint,
    manager: Arc<AgentManager>,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl RunningDaemon {
    pub fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    pub fn manager(&self) -> &Arc<AgentManager> {
        &self.manager
    }

    pub async fn shutdown(mut self) {
        self.manager.shutdown_all().await;
        let _ = self.shutdown_tx.send(true);
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.await;
        }
    }

    pub async fn wait(mut self) {
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.await;
        }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Binds the IPC listener synchronously and spawns the multi-client accept loop.
pub async fn start_daemon_server(config: DaemonConfig) -> Result<RunningDaemon> {
    let endpoint = config.endpoint.clone();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let manager = AgentManager::new(config, shutdown_tx.clone())?;

    #[cfg(windows)]
    let mut server = {
        use tokio::net::windows::named_pipe::ServerOptions;
        ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&endpoint.address)
            .with_context(|| {
                format!(
                    "failed to bind Windows named pipe {}",
                    endpoint.address
                )
            })?
    };

    #[cfg(not(windows))]
    let listener = {
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::{UnixListener, UnixStream};
        let sock_path = PathBuf::from(&endpoint.address);
        if let Some(parent) = sock_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if sock_path.exists() {
            if UnixStream::connect(&sock_path).await.is_ok() {
                bail!(
                    "another tylosd instance is already listening on {}",
                    sock_path.display()
                );
            }
            let _ = std::fs::remove_file(&sock_path);
        }
        let bound = UnixListener::bind(&sock_path).with_context(|| {
            format!("failed to bind Unix socket {}", sock_path.display())
        })?;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
        bound
    };

    let endpoint_bg = endpoint.clone();
    let mgr_bg = Arc::clone(&manager);
    let join_handle = tokio::spawn(async move {
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = server.connect() => {
                        match accept_res {
                            Ok(()) => {
                                // Immediately create the next listening pipe instance BEFORE
                                // spawning the client handler so concurrent SubscribeEvents + CLI
                                // commands never hit ERROR_PIPE_BUSY.
                                match ServerOptions::new()
                                    .reject_remote_clients(true)
                                    .create(&endpoint_bg.address)
                                {
                                    Ok(next_server) => {
                                        let connected = std::mem::replace(&mut server, next_server);
                                        let m = Arc::clone(&mgr_bg);
                                        tokio::spawn(async move {
                                            handle_client(IpcConnection::new(connected), m).await;
                                        });
                                    }
                                    Err(err) => {
                                        tracing::error!(
                                            "failed to allocate next named pipe instance for {}: {err}",
                                            endpoint_bg.address
                                        );
                                        let m = Arc::clone(&mgr_bg);
                                        tokio::spawn(async move {
                                            handle_client(IpcConnection::new(server), m).await;
                                        });
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!("named pipe accept error: {err}");
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            }
                        }
                    }
                }
            }
        }

        #[cfg(not(windows))]
        {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _addr)) => {
                                let m = Arc::clone(&mgr_bg);
                                tokio::spawn(async move {
                                    handle_client(IpcConnection::new(stream), m).await;
                                });
                            }
                            Err(err) => {
                                tracing::warn!("unix socket accept error: {err}");
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            }
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&endpoint_bg.address);
        }
    });

    Ok(RunningDaemon {
        endpoint,
        manager,
        shutdown_tx,
        join_handle: Some(join_handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tylos_ai::{LlmProviderConfig, LlmProviderKind};
    use tylos_git::MergeStrategy;
    use tylos_ipc::IpcClient;
    use tylos_workspace::ProjectRegistry;

    fn run_git(cwd: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(cwd).args(args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_temp_repo(label: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("tylos_daemon_{label}_{}_{nanos}", std::process::id()));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "test@tylos.dev"]);
        run_git(&repo, &["config", "user.name", "Tylos Test"]);
        fs::write(repo.join("README.md"), "# Test Repo\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "initial"]);
        (base, repo)
    }

    async fn spawn_mock_openai_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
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
                    let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"Hello from mock daemon agent!\"}}]}\n\n";
                    let done = "data: [DONE]\n\n";
                    let body = format!("{chunk}{done}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn daemon_reconciles_stale_tasks_on_startup() {
        let (base, repo) = init_temp_repo("reconcile");
        let cfg_dir = base.join("config");
        fs::create_dir_all(&cfg_dir).unwrap();

        let mut reg = ProjectRegistry::default();
        let proj = reg.register_or_touch(repo.clone(), Some("TestProj".to_string()), None);
        reg.save_to(&cfg_dir.join("projects.json")).unwrap();

        let store = AgentTaskStore {
            project_id: proj.id.clone(),
            tasks: vec![AgentTaskRecord {
                id: "stale-task-1".to_string(),
                project_id: proj.id.clone(),
                repo_root: repo.clone(),
                title: "Interrupted task".to_string(),
                prompt: "Do work".to_string(),
                agent_profile_id: "tylos-native".to_string(),
                workspace_kind: TaskWorkspaceKind::CurrentTree,
                status: PersistedTaskStatus::Running,
                status_note: None,
                fan_out_group_id: None,
                threads: Vec::new(),
                review_annotations: Vec::new(),
                diff_additions: 0,
                diff_deletions: 0,
                created_at_unix: 100,
                updated_at_unix: 100,
                ..Default::default()
            }],
        };
        let store_path = cfg_dir
            .join("tasks")
            .join(format!("{}.json", sanitize_component(&proj.id)));
        store.save_to(&store_path).unwrap();

        let endpoint = IpcEndpoint::test_endpoint("reconcile");
        let daemon = start_daemon_server(DaemonConfig {
            endpoint: endpoint.clone(),
            config_dir_override: Some(cfg_dir.clone()),
            log_dir_override: Some(base.join("logs")),
            extra_profiles: Vec::new(),
        })
        .await
        .unwrap();

        let client = IpcClient::new(endpoint);
        let resp = client
            .request(DaemonRequest::ListTasks { project_root: None })
            .await
            .unwrap();
        match resp {
            DaemonResponse::TaskList { tasks } => {
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].id, "stale-task-1");
                assert_eq!(tasks[0].status, PersistedTaskStatus::Failed);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        daemon.shutdown().await;
        let _ = fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn concurrent_event_stream_and_task_lifecycle_round_trip() {
        let (base, repo) = init_temp_repo("lifecycle");
        let cfg_dir = base.join("config");
        let log_dir = base.join("logs");
        let llm_url = spawn_mock_openai_server().await;

        let mock_profile = AgentProfile {
            id: "mock-native".to_string(),
            name: "Mock Native".to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: Vec::new(),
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
            is_builtin: false,
            available_hint: None,
        };

        let endpoint = IpcEndpoint::test_endpoint("lifecycle");
        let daemon = start_daemon_server(DaemonConfig {
            endpoint: endpoint.clone(),
            config_dir_override: Some(cfg_dir),
            log_dir_override: Some(log_dir),
            extra_profiles: vec![mock_profile],
        })
        .await
        .unwrap();

        let client = IpcClient::new(endpoint);

        // Open a long-lived event stream FIRST (simulating UI SubscribeEvents).
        let mut sub = client.subscribe_events(None).await.unwrap();

        // Concurrently issue Ping + StartTask over separate connections (must NOT hit ERROR_PIPE_BUSY).
        match client.ping().await.unwrap() {
            DaemonResponse::Pong { pid, .. } => assert!(pid > 0),
            other => panic!("expected Pong, got {other:?}"),
        }

        let started = match client
            .request(DaemonRequest::StartTask(StartTaskParams {
                project_root: repo.clone(),
                prompt: "Say hello".to_string(),
                title: Some("Greeting Task".to_string()),
                agent_profile_id: Some("mock-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: true,
                ..Default::default()
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskStarted { task } => task,
            other => panic!("expected TaskStarted, got {other:?}"),
        };

        let wt_path = started
            .workspace_kind
            .worktree_path()
            .expect("expected worktree")
            .to_path_buf();
        assert!(wt_path.exists());

        // Wait on the live subscription until TurnCompleted arrives.
        let mut saw_markdown = false;
        let mut saw_turn_done = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(3), sub.next_event())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let DaemonEvent::Agent { event, .. } = ev
                && event.task_id() == started.id
            {
                match event {
                    AgentEvent::MarkdownDelta { delta, .. } => {
                        if delta.contains("mock daemon agent") {
                            saw_markdown = true;
                        }
                    }
                    AgentEvent::TurnCompleted { .. } => {
                        saw_turn_done = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_markdown && saw_turn_done);

        // Verify SendPrompt follow-up and StopTask
        match client
            .request(DaemonRequest::SendPrompt {
                task_id: started.id.clone(),
                prompt: "Second turn".to_string(),
                attachments: Vec::new(),
            })
            .await
            .unwrap()
        {
            DaemonResponse::Ok { .. } => {}
            other => panic!("expected Ok from SendPrompt, got {other:?}"),
        }

        // Wait briefly for the second turn completion event on the live stream
        let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut saw_second_turn = false;
        while tokio::time::Instant::now() < deadline2 {
            if let Ok(Ok(Some(DaemonEvent::Agent {
                event: AgentEvent::TurnCompleted { task_id, .. },
                ..
            }))) = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next_event()).await
                && task_id == started.id
            {
                saw_second_turn = true;
                break;
            }
        }
        assert!(saw_second_turn);

        // Make a commit in the task's worktree, verify GetTaskDiff + GetTaskLogs + MergeTask.
        fs::write(wt_path.join("feature.txt"), "daemon feature\n").unwrap();
        run_git(&wt_path, &["add", "."]);
        run_git(&wt_path, &["commit", "-m", "add feature"]);

        match client
            .request(DaemonRequest::GetTaskDiff {
                task_id: started.id.clone(),
            })
            .await
            .unwrap()
        {
            DaemonResponse::TaskDiff { summary, .. } => {
                assert_eq!(summary.files_changed, 1);
                assert!(summary.raw_patch.contains("daemon feature"));
            }
            other => panic!("expected TaskDiff, got {other:?}"),
        }

        match client
            .request(DaemonRequest::GetTaskLogs {
                task_id: started.id.clone(),
                tail_lines: 20,
            })
            .await
            .unwrap()
        {
            DaemonResponse::TaskLogs { content, .. } => {
                assert!(content.contains("Hello from mock daemon agent!"));
            }
            other => panic!("expected TaskLogs, got {other:?}"),
        }

        match client
            .request(DaemonRequest::MergeTask(MergeTaskParams {
                task_id: started.id.clone(),
                target_branch: Some("main".to_string()),
                strategy: MergeStrategy::Merge,
                commit_message: Some("Merge daemon feature".to_string()),
                remove_worktree: true,
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskMerged {
                merged_sha,
                target_branch,
                ..
            } => {
                assert!(!merged_sha.is_empty());
                assert_eq!(target_branch, "main");
            }
            other => panic!("expected TaskMerged, got {other:?}"),
        }

        assert!(repo.join("feature.txt").is_file());

        // Test ArchiveTask on a second task with uncommitted/dirty worktree, plus clean Shutdown.
        let dirty_task = match client
            .request(DaemonRequest::StartTask(StartTaskParams {
                project_root: repo.clone(),
                prompt: "Dirty worktree test".to_string(),
                title: Some("Dirty Task".to_string()),
                agent_profile_id: Some("mock-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: true,
                ..Default::default()
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskStarted { task } => task,
            other => panic!("expected TaskStarted, got {other:?}"),
        };
        let dirty_wt = dirty_task
            .workspace_kind
            .worktree_path()
            .unwrap()
            .to_path_buf();
        fs::write(dirty_wt.join("uncommitted.txt"), "dirty changes\n").unwrap();

        match client
            .request(DaemonRequest::ArchiveTask {
                task_id: dirty_task.id.clone(),
            })
            .await
            .unwrap()
        {
            DaemonResponse::Ok { .. } => {}
            other => panic!("expected Ok from ArchiveTask, got {other:?}"),
        }
        assert!(!dirty_wt.exists());
        match client
            .request(DaemonRequest::ListTasks { project_root: None })
            .await
            .unwrap()
        {
            DaemonResponse::TaskList { tasks } => {
                let archived = tasks.iter().find(|t| t.id == dirty_task.id).unwrap();
                assert_eq!(archived.status, PersistedTaskStatus::Archived);
            }
            other => panic!("expected TaskList, got {other:?}"),
        }

        // Verify MergeTask auto-commits dirty worktree changes cleanly.
        let merge_dirty = match client
            .request(DaemonRequest::StartTask(StartTaskParams {
                project_root: repo.clone(),
                prompt: "Auto commit merge".to_string(),
                title: Some("Dirty Merge".to_string()),
                agent_profile_id: Some("mock-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: true,
                ..Default::default()
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskStarted { task } => task,
            other => panic!("expected TaskStarted, got {other:?}"),
        };
        let merge_wt = merge_dirty
            .workspace_kind
            .worktree_path()
            .unwrap()
            .to_path_buf();
        fs::write(merge_wt.join("dirty_merged.txt"), "auto committed\n").unwrap();
        match client
            .request(DaemonRequest::MergeTask(MergeTaskParams {
                task_id: merge_dirty.id.clone(),
                target_branch: Some("main".to_string()),
                strategy: MergeStrategy::Squash,
                commit_message: Some("Squash dirty worktree".to_string()),
                remove_worktree: true,
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskMerged { .. } => {}
            other => panic!("expected TaskMerged, got {other:?}"),
        }
        assert!(repo.join("dirty_merged.txt").is_file());

        daemon.shutdown().await;
        let _ = fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn start_task_avoids_id_and_worktree_collisions_across_restarts() {
        let (base, repo) = init_temp_repo("restart_ids");
        let cfg_dir = base.join("config");
        let log_dir = base.join("logs");
        let llm_url = spawn_mock_openai_server().await;

        let make_profile = |url: String| AgentProfile {
            id: "mock-native".to_string(),
            name: "Mock Native".to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            llm_config: Some(LlmProviderConfig {
                kind: LlmProviderKind::OpenAiCompatible,
                base_url: url,
                api_key: None,
                model: "mock-model".to_string(),
                temperature: Some(0.0),
                max_tokens: None,
                keep_alive_secs: 30,
            }),
            is_builtin: false,
            available_hint: None,
        };

        // First daemon instance creates a task with a worktree
        let ep1 = IpcEndpoint::test_endpoint("restart_1");
        let d1 = start_daemon_server(DaemonConfig {
            endpoint: ep1.clone(),
            config_dir_override: Some(cfg_dir.clone()),
            log_dir_override: Some(log_dir.clone()),
            extra_profiles: vec![make_profile(llm_url.clone())],
        })
        .await
        .unwrap();

        let c1 = IpcClient::new(ep1);
        let t1 = match c1
            .request(DaemonRequest::StartTask(StartTaskParams {
                project_root: repo.clone(),
                prompt: "".to_string(),
                title: Some("Task One".to_string()),
                agent_profile_id: Some("mock-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: true,
                ..Default::default()
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskStarted { task } => task,
            other => panic!("expected TaskStarted, got {other:?}"),
        };
        let wt1 = t1.workspace_kind.worktree_path().unwrap().to_path_buf();
        assert!(wt1.exists());

        // Shutdown via IPC request and verify Ok response is received cleanly
        match c1.request(DaemonRequest::Shutdown).await.unwrap() {
            DaemonResponse::Ok { .. } => {}
            other => panic!("expected Ok from Shutdown, got {other:?}"),
        }
        d1.wait().await;

        // Simulate process restart by resetting TASK_ID_SEQ back to 1
        TASK_ID_SEQ.store(1, Ordering::SeqCst);

        let ep2 = IpcEndpoint::test_endpoint("restart_2");
        let d2 = start_daemon_server(DaemonConfig {
            endpoint: ep2.clone(),
            config_dir_override: Some(cfg_dir.clone()),
            log_dir_override: Some(log_dir),
            extra_profiles: vec![make_profile(llm_url)],
        })
        .await
        .unwrap();

        let c2 = IpcClient::new(ep2);
        let t2 = match c2
            .request(DaemonRequest::StartTask(StartTaskParams {
                project_root: repo.clone(),
                prompt: "Run after restart".to_string(),
                title: Some("Task Two".to_string()),
                agent_profile_id: Some("mock-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: true,
                ..Default::default()
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskStarted { task } => task,
            other => panic!("expected TaskStarted, got {other:?}"),
        };
        let wt2 = t2.workspace_kind.worktree_path().unwrap().to_path_buf();
        assert_ne!(t1.id, t2.id);
        assert_ne!(t1.active_thread_id, t2.active_thread_id);
        assert_ne!(wt1, wt2);
        assert!(wt2.exists());

        // Shutdown via IPC and verify active Running task is persisted as Exited
        match c2.request(DaemonRequest::Shutdown).await.unwrap() {
            DaemonResponse::Ok { .. } => {}
            other => panic!("expected Ok from Shutdown, got {other:?}"),
        }
        d2.wait().await;

        let db = TylosDatabase::open_in_dir(&cfg_dir).unwrap();
        let reg = db.load_projects().unwrap();
        let proj = reg.get_by_root(&repo).unwrap();
        let store = db.load_project_store(&proj.id).unwrap();
        let saved_t2 = store.find_task(&t2.id).unwrap();
        assert!(
            !saved_t2.status.is_active(),
            "expected inactive saved_t2 after shutdown, got status={:?}, note={:?}, threads={:?}",
            saved_t2.status,
            saved_t2.status_note,
            saved_t2.threads.len()
        );

        let _ = remove_worktree(&repo, &wt1, true, None);
        let _ = remove_worktree(&repo, &wt2, true, None);
        let _ = fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn ipc_v2_detail_annotations_replay_and_schedules() {
        let (base, repo) = init_temp_repo("ipc_v2");
        let cfg_dir = base.join("config");
        let log_dir = base.join("logs");
        let llm_url = spawn_mock_openai_server().await;

        let mock_profile = AgentProfile {
            id: "mock-native".to_string(),
            name: "Mock Native".to_string(),
            tier: AgentTier::NativeAi,
            command: None,
            args: Vec::new(),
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
            is_builtin: false,
            available_hint: None,
        };

        let endpoint = IpcEndpoint::test_endpoint("ipc_v2");
        let daemon = start_daemon_server(DaemonConfig {
            endpoint: endpoint.clone(),
            config_dir_override: Some(cfg_dir),
            log_dir_override: Some(log_dir),
            extra_profiles: vec![mock_profile],
        })
        .await
        .unwrap();

        let client = IpcClient::new(endpoint);

        // Start a task first (events will be recorded into journal).
        let started = match client
            .request(DaemonRequest::StartTask(StartTaskParams {
                project_root: repo.clone(),
                prompt: "Hello v2".to_string(),
                title: Some("V2 Task".to_string()),
                agent_profile_id: Some("mock-native".to_string()),
                base_branch: Some("main".to_string()),
                use_worktree: false,
                tags: vec!["v2".to_string()],
                ..Default::default()
            }))
            .await
            .unwrap()
        {
            DaemonResponse::TaskStarted { task } => task,
            other => panic!("expected TaskStarted, got {other:?}"),
        };

        // Subscribe with since_seq = Some(0) AFTER starting the task — must replay missed events!
        let mut sub = client
            .subscribe_events_since(Some(started.id.clone()), Some(0))
            .await
            .unwrap();
        let mut saw_replay_turn_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(Some(DaemonEvent::Agent {
                event: AgentEvent::TurnCompleted { task_id, .. },
                ..
            }))) = tokio::time::timeout(Duration::from_secs(2), sub.next_event()).await
                && task_id == started.id
            {
                saw_replay_turn_done = true;
                break;
            }
        }
        assert!(saw_replay_turn_done, "expected TurnCompleted via journal replay");

        // SaveAnnotations + GetTask round-trip
        let ann = ReviewAnnotation {
            id: "ann-1".to_string(),
            file_path: "README.md".to_string(),
            line: 1,
            end_line: Some(2),
            note: "Add badges".to_string(),
            resolved: false,
            created_at_unix: 100,
            ..Default::default()
        };
        match client
            .request(DaemonRequest::SaveAnnotations {
                task_id: started.id.clone(),
                annotations: vec![ann],
            })
            .await
            .unwrap()
        {
            DaemonResponse::Ok { .. } => {}
            other => panic!("expected Ok from SaveAnnotations, got {other:?}"),
        }

        match client
            .request(DaemonRequest::GetTask {
                task_id: started.id.clone(),
            })
            .await
            .unwrap()
        {
            DaemonResponse::TaskDetail { task, .. } => {
                assert_eq!(task.id, started.id);
                assert_eq!(task.tags, vec!["v2"]);
                assert_eq!(task.review_annotations.len(), 1);
                assert_eq!(task.review_annotations[0].note, "Add badges");
            }
            other => panic!("expected TaskDetail, got {other:?}"),
        }

        // UpsertSchedule + ListSchedules + DeleteSchedule round-trip
        let sched = tylos_workspace::ScheduledTaskRecord {
            id: "sched-nightly".to_string(),
            name: "Nightly Audit".to_string(),
            project_root: repo.clone(),
            prompt: "Run checks".to_string(),
            agent_profile_id: Some("mock-native".to_string()),
            use_worktree: true,
            interval_secs: Some(3600),
            cron_expr: None,
            enabled: true,
            last_run_unix: None,
            next_run_unix: 0,
            last_task_id: None,
        };
        match client
            .request(DaemonRequest::UpsertSchedule { schedule: sched })
            .await
            .unwrap()
        {
            DaemonResponse::ScheduleList { schedules } => {
                assert_eq!(schedules.len(), 1);
                assert!(schedules[0].next_run_unix > 0);
            }
            other => panic!("expected ScheduleList, got {other:?}"),
        }

        match client
            .request(DaemonRequest::DeleteSchedule {
                schedule_id: "sched-nightly".to_string(),
            })
            .await
            .unwrap()
        {
            DaemonResponse::ScheduleList { schedules } => assert!(schedules.is_empty()),
            other => panic!("expected empty ScheduleList, got {other:?}"),
        }

        daemon.shutdown().await;
        let _ = fs::remove_dir_all(base);
    }
}
